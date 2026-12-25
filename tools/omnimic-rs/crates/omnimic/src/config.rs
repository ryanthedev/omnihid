use serde::{Deserialize, Deserializer, Serialize, de::Error};
use std::{
    collections::{BTreeMap, HashSet},
    io,
    net::IpAddr,
    path::Path,
};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub name: String,
    #[serde(alias = "host", deserialize_with = "Option::deserialize")]
    pub ssh: Option<String>,
}

type Slots = BTreeMap<String, Slot>;
fn slots<'de, D: Deserializer<'de>>(d: D) -> Result<Slots, D::Error> {
    struct UniqueSlots;
    impl<'de> serde::de::Visitor<'de> for UniqueSlots {
        type Value = Slots;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of distinct slot IDs")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(self, mut input: M) -> Result<Slots, M::Error> {
            let mut map = Slots::new();
            while let Some((k, v)) = input.next_entry()? {
                if map.insert(k, v).is_some() {
                    return Err(M::Error::custom("duplicate slot ID"));
                }
            }
            Ok(map)
        }
    }
    let map = d.deserialize_map(UniqueSlots)?;
    let mut names = HashSet::new();
    for (key, s) in &map {
        let id = |s: &str| matches!(s, "0" | "1" | "2" | "3");
        if !id(key)
            || id(&s.name)
            || !(1..=32).contains(&s.name.len())
            || !s
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || !names.insert(&s.name)
        {
            return Err(D::Error::custom(format!(
                "invalid slot or duplicate name at {key}"
            )));
        }
        if let Some(host) = &s.ssh
            && (!(1..=128).contains(&host.len())
                || host.starts_with('-')
                || !host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.@-".contains(&b)))
        {
            return Err(D::Error::custom(format!("invalid SSH host at {key}")));
        }
    }
    Ok(map)
}
fn input<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let name = Option::<String>::deserialize(d)?;
    if let Some(s) = name.as_ref() {
        let lower = s.to_ascii_lowercase();
        if lower.contains("blackhole") {
            return Err(D::Error::custom("BlackHole input would cause feedback"));
        }
        if lower.contains("omnimic") {
            return Err(D::Error::custom("OmniMic input would cause feedback"));
        }
    }
    Ok(name)
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    #[serde(deserialize_with = "slots")]
    pub slots: Slots,
    pub log_path: String,
    #[serde(deserialize_with = "input")]
    pub input_device: Option<String>,
    pub remote_bin: String,
    /// Deprecated v1 path, retained for migration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_sink: Option<String>,
    pub dsp: Dsp,
    pub network: Network,
    pub privacy: Privacy,
    pub logging: Logging,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            slots: [
                ("0", "ska", Some("ska")),
                ("1", "mac", None),
                ("2", "vana", Some("vana")),
            ]
            .into_iter()
            .map(|(k, name, host)| {
                (
                    k.into(),
                    Slot {
                        name: name.into(),
                        ssh: host.map(String::from),
                    },
                )
            })
            .collect(),
            log_path: "/Users/r/repos/omnihid/logs/latest.log".into(),
            input_device: None,
            remote_bin: "~/.local/bin/omnimic".into(),
            remote_sink: None,
            dsp: Dsp::default(),
            network: Network::default(),
            privacy: Privacy::default(),
            logging: Logging::default(),
        }
    }
}
impl Config {
    pub fn load(path: &Path) -> io::Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
    /// Like [`Config::load`], but `None` when there is no file.
    pub fn load_optional(path: &Path) -> io::Result<Option<Self>> {
        match Self::load(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            result => result.map(Some),
        }
    }
    /// Validate and atomically persist the config file.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        self.dsp.validate().map_err(io::Error::other)?;
        crate::state::atomic_json(path, self)
    }
}
pub fn migrate(path: &Path) -> io::Result<()> {
    let config = Config::load(path)?;
    crate::state::atomic_json(path, &config)
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenoiserKind {
    #[default]
    Off,
    Rnnoise,
    Dfn3,
}
impl DenoiserKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Rnnoise => "rnnoise",
            Self::Dfn3 => "dfn3",
        }
    }
}
impl std::fmt::Display for DenoiserKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
impl From<DenoiserKind> for crate::denoise::DenoiserKind {
    fn from(kind: DenoiserKind) -> Self {
        match kind {
            DenoiserKind::Off => Self::Off,
            DenoiserKind::Rnnoise => Self::Rnnoise,
            DenoiserKind::Dfn3 => Self::Dfn3,
        }
    }
}
impl From<crate::denoise::DenoiserKind> for DenoiserKind {
    fn from(kind: crate::denoise::DenoiserKind) -> Self {
        match kind {
            crate::denoise::DenoiserKind::Off => Self::Off,
            crate::denoise::DenoiserKind::Rnnoise => Self::Rnnoise,
            crate::denoise::DenoiserKind::Dfn3 => Self::Dfn3,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverloadPolicy {
    Silence,
    #[default]
    DelayedDry,
}
impl OverloadPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Silence => "silence",
            Self::DelayedDry => "delayed_dry",
        }
    }
}
impl From<OverloadPolicy> for crate::denoise::OverloadPolicy {
    fn from(policy: OverloadPolicy) -> Self {
        match policy {
            OverloadPolicy::Silence => Self::Silence,
            OverloadPolicy::DelayedDry => Self::DelayedDry,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Dsp {
    #[serde(deserialize_with = "gain")]
    pub gain_db: f64,
    #[serde(deserialize_with = "hpf")]
    pub hpf_hz: f64,
    #[serde(deserialize_with = "ceiling")]
    pub limiter_ceiling_dbfs: f64,
    pub denoiser: DenoiserKind,
    #[serde(deserialize_with = "attenuation_limit")]
    pub attenuation_limit_db: Option<f64>,
    #[serde(deserialize_with = "mix")]
    pub mix: f64,
    pub overload_policy: OverloadPolicy,
}
impl Dsp {
    pub fn validate(&self) -> Result<(), String> {
        if !self.gain_db.is_finite() || !(-12.0..=18.0).contains(&self.gain_db) {
            return Err("gain_db outside [-12,18]".into());
        }
        if !self.hpf_hz.is_finite() || (self.hpf_hz != 0. && !(20.0..=300.0).contains(&self.hpf_hz))
        {
            return Err("hpf_hz must be zero or 20..300".into());
        }
        if !self.limiter_ceiling_dbfs.is_finite()
            || !(-6.0..=-0.1).contains(&self.limiter_ceiling_dbfs)
        {
            return Err("limiter_ceiling_dbfs outside [-6,-0.1]".into());
        }
        if let Some(db) = self.attenuation_limit_db
            && (!db.is_finite() || !(0.0..=60.0).contains(&db))
        {
            return Err("attenuation_limit_db outside [0,60]".into());
        }
        if !self.mix.is_finite() || !(0.0..=1.0).contains(&self.mix) {
            return Err("mix outside [0,1]".into());
        }
        Ok(())
    }
}
impl From<&Dsp> for crate::dsp::pipeline::Settings {
    fn from(dsp: &Dsp) -> Self {
        Self {
            gain_db: dsp.gain_db,
            hpf_hz: dsp.hpf_hz,
            limiter_ceiling_dbfs: dsp.limiter_ceiling_dbfs,
        }
    }
}
impl From<&Dsp> for crate::denoise::DenoiserConfig {
    fn from(dsp: &Dsp) -> Self {
        Self {
            kind: dsp.denoiser.into(),
            attenuation_limit_db: dsp.attenuation_limit_db.map(|x| x as f32),
            mix: dsp.mix as f32,
            overload_policy: dsp.overload_policy.into(),
        }
    }
}
impl Default for Dsp {
    fn default() -> Self {
        Self {
            gain_db: 0.,
            hpf_hz: 0.,
            limiter_ceiling_dbfs: -1.,
            denoiser: DenoiserKind::Off,
            attenuation_limit_db: Some(15.0),
            mix: 1.0,
            overload_policy: OverloadPolicy::default(),
        }
    }
}
fn gain<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let x = f64::deserialize(d)?;
    if x.is_finite() && (-12.0..=18.0).contains(&x) {
        Ok(x)
    } else {
        Err(D::Error::custom("gain_db outside [-12,18]"))
    }
}
fn hpf<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let x = f64::deserialize(d)?;
    if x.is_finite() && (x == 0. || (20.0..=300.0).contains(&x)) {
        Ok(x)
    } else {
        Err(D::Error::custom("hpf_hz must be zero or 20..300"))
    }
}
fn ceiling<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let x = f64::deserialize(d)?;
    if x.is_finite() && (-6.0..=-0.1).contains(&x) {
        Ok(x)
    } else {
        Err(D::Error::custom("limiter_ceiling_dbfs outside [-6,-0.1]"))
    }
}
fn attenuation_limit<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let x = Option::<f64>::deserialize(d)?;
    if let Some(v) = x
        && (!v.is_finite() || !(0.0..=60.0).contains(&v))
    {
        return Err(D::Error::custom("attenuation_limit_db outside [0,60]"));
    }
    Ok(x)
}
fn mix<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let x = f64::deserialize(d)?;
    if x.is_finite() && (0.0..=1.0).contains(&x) {
        Ok(x)
    } else {
        Err(D::Error::custom("mix outside [0,1]"))
    }
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Network {
    pub prefer_lan: bool,
    pub overlay_ips: BTreeMap<String, IpAddr>,
}
impl Default for Network {
    fn default() -> Self {
        Self {
            prefer_lan: true,
            overlay_ips: BTreeMap::new(),
        }
    }
}
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RebootMutePolicy {
    #[default]
    Reset,
    Preserve,
    AlwaysMuted,
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalMode {
    #[default]
    Follow,
    Always,
    Off,
}
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Privacy {
    pub reboot_mute_policy: RebootMutePolicy,
    pub local_mode: LocalMode,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Logging {
    pub level: Level,
    #[serde(deserialize_with = "positive")]
    pub max_bytes: u64,
    #[serde(deserialize_with = "positive")]
    pub max_files: u64,
    pub dedup_window_secs: u64,
}
fn positive<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    std::num::NonZeroU64::deserialize(d).map(|n| n.get())
}
impl Default for Logging {
    fn default() -> Self {
        Self {
            level: Level::Info,
            max_bytes: 5 * 1024 * 1024,
            max_files: 3,
            dedup_window_secs: 30,
        }
    }
}
