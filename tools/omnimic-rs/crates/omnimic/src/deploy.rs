//! `omnimic deploy`: replace the binary on every remote, or leave it as it was.
use crate::{
    config::Config,
    ops::{Call, Input, Ops, quote, remote_path},
    sink::{AUTO_DEVICE, DEVICE, DeviceHealth},
};
use serde_json::Value;
use std::{fs, io, path::Path, time::Duration};

/// Where v1 keeps its sink unless its config says otherwise.
const V1_SINK: &str = "~/.local/bin/omnimic-sink";

/// macOS file names usually ignore case.
fn same_name(a: &str, b: &str) -> bool {
    a.to_uppercase() == b.to_uppercase()
}
/// Reads the binary from its input. Nothing is replaced until the new one has proved itself.
/// Only the remote knows which paths are the same file, so it is what protects v1's sink.
fn script(config: &Config, size: u64, version: &str) -> String {
    let dest = remote_path(&config.remote_bin);
    let (version, device) = (quote(version), quote(AUTO_DEVICE));
    let legacy: Vec<_> = [Some(V1_SINK), config.remote_sink.as_deref()]
        .into_iter()
        .flatten()
        .map(remote_path)
        .collect();
    let legacy = legacy.join(" ");
    format!(
        r#"set -eu
dest={dest}
dir=$(dirname "$dest")
mkdir -p "$dir"
tmp=$(mktemp "$dir/.omnimic.XXXXXX")
trap 'rm -f "$tmp"' EXIT
cat > "$tmp"
if [ "$(wc -c < "$tmp")" -ne {size} ]; then echo "the upload is incomplete" >&2; exit 1; fi
chmod 0755 "$tmp"
found=$("$tmp" --version)
if [ "$found" != {version} ]; then echo "version mismatch: $found" >&2; exit 1; fi
"$tmp" sink --check-device {device}
if [ -d "$dest" ]; then echo "$dest is a directory" >&2; exit 1; fi
for v1 in {legacy}; do
  if [ "$dest" -ef "$v1" ]; then
    echo "$dest is the same file as the v1 sink $v1, which rollback-v1 needs" >&2
    exit 1
  fi
done
mv -f "$tmp" "$dest"
"#
    )
}
/// Ship `binary` to every configured remote. One that fails does not hold up the others.
pub fn deploy(ops: &Ops<'_>, config: &Config, binary: &Path, allow_adhoc: bool) -> io::Result<()> {
    if Path::new(&config.remote_bin)
        .file_name()
        .is_none_or(|n| same_name(&n.to_string_lossy(), "omnimic-sink"))
        || config
            .remote_sink
            .as_deref()
            .is_some_and(|sink| same_name(sink, &config.remote_bin))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "remote_bin names the v1 sink, which rollback-v1 needs",
        ));
    }
    let mut aliases: Vec<_> = config
        .slots
        .values()
        .filter_map(|s| s.ssh.as_ref())
        .collect();
    aliases.sort();
    aliases.dedup();
    if aliases.is_empty() {
        return Err(io::Error::other("no slot in the config has an ssh host"));
    }
    let dir = tempfile::tempdir()?;
    let staged = ops.stage(binary, dir.path(), allow_adhoc)?;
    let version = ops.version(&staged)?;
    let command = script(config, fs::metadata(&staged)?.len(), &version);
    let mut failed = Vec::new();
    for alias in aliases {
        // Do not depend on which login shell the remote has.
        let command = format!("exec /bin/sh -c {}", quote(&command));
        let mut call = Call::ssh(alias, command, Duration::from_secs(120));
        call.stdin = Input::File(staged.to_path_buf());
        match ops.check(&call) {
            Ok(reply) => {
                ops.say(format!("{alias}: deployed {version}"));
                let report = |line: &str| serde_json::from_str::<Value>(line).ok();
                let report = reply.stdout.lines().rev().find_map(report);
                if let Some(DeviceHealth::WrongRate(e)) = report.as_ref().map(DeviceHealth::of) {
                    let dev_name = report
                        .as_ref()
                        .and_then(|r| r["name"].as_str())
                        .unwrap_or(DEVICE);
                    ops.say(format!(
                        "{alias}: WARNING: {dev_name}: {e}. The sink corrects this when it starts"
                    ));
                }
            }
            Err(e) => {
                ops.say(format!("{alias}: FAILED, its binary is unchanged: {e}"));
                failed.push(alias.as_str());
            }
        }
    }
    if failed.is_empty() {
        ops.say(
            "A running router uses the new binary once restarted: omnimic stop && omnimic start",
        );
        return Ok(());
    }
    Err(io::Error::other(format!(
        "deploy failed on {}",
        failed.join(", ")
    )))
}
