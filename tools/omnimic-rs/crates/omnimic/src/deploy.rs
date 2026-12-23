//! `omnimic deploy`: replace the binary on every remote, or leave it as it was.
use crate::{
    config::Config,
    ops::{Call, Ops, quote, remote_path},
    sink::DEVICE,
};
use std::{fs, io, path::Path, time::Duration};

/// Reads the binary from its input. Nothing is replaced until the new one has proved itself.
fn script(remote_bin: &str, size: u64, version: &str) -> String {
    let (dest, version, device) = (remote_path(remote_bin), quote(version), quote(DEVICE));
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
mv -f "$tmp" "$dest"
"#
    )
}
/// Ship `binary` to every configured remote. One that fails does not hold up the others.
pub fn deploy(ops: &Ops<'_>, config: &Config, binary: &Path, allow_adhoc: bool) -> io::Result<()> {
    if Path::new(&config.remote_bin)
        .file_name()
        .is_none_or(|n| n == "omnimic-sink")
        || config.remote_sink.as_deref() == Some(&*config.remote_bin)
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
    let command = script(&config.remote_bin, fs::metadata(&staged)?.len(), &version);
    let mut failed = Vec::new();
    for alias in aliases {
        // Do not depend on which login shell the remote has.
        let command = format!("exec /bin/sh -c {}", quote(&command));
        let mut call = Call::ssh(alias, command, Duration::from_secs(120));
        call.stdin = Some(staged.to_path_buf());
        match ops.check(&call) {
            Ok(_) => ops.say(format!("{alias}: deployed {version}")),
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
