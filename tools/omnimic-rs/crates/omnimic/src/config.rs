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
}
pub fn migrate(path: &Path) -> io::Result<()> {
    let config = Config::load(path)?;
    crate::state::atomic_json(path, &config)
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Dsp {
    #[serde(deserialize_with = "gain")]
    pub gain_db: f64,
    #[serde(deserialize_with = "hpf")]
    pub hpf_hz: f64,
    #[serde(deserialize_with = "ceiling")]
    pub limiter_ceiling_dbfs: f64,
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
impl Default for Dsp {
    fn default() -> Self {
        Self {
            gain_db: 0.,
            hpf_hz: 0.,
            limiter_ceiling_dbfs: -1.,
        }
    }
}
fn gain<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let x = f64::deserialize(d)?;
    if (-12.0..=18.0).contains(&x) {
        Ok(x)
    } else {
        Err(D::Error::custom("gain_db outside [-12,18]"))
    }
}
fn hpf<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let x = f64::deserialize(d)?;
    if x == 0. || (20.0..=300.0).contains(&x) {
        Ok(x)
    } else {
        Err(D::Error::custom("hpf_hz must be zero or 20..300"))
    }
}
fn ceiling<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let x = f64::deserialize(d)?;
    if (-6.0..=-0.1).contains(&x) {
        Ok(x)
    } else {
        Err(D::Error::custom("limiter_ceiling_dbfs outside [-6,-0.1]"))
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
