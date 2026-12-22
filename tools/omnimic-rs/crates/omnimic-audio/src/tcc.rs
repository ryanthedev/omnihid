//! Microphone consent, and the signing identity that consent is bound to.
use crate::backend::MicAuthorization;
use block2::RcBlock;
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
use std::{io, path::Path, process::Command, sync::mpsc, time::Duration};

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Read the current status. Never prompts.
pub fn authorization_status() -> MicAuthorization {
    // SAFETY: reads an immutable framework constant.
    let Some(audio) = (unsafe { AVMediaTypeAudio }) else {
        return MicAuthorization::Restricted;
    };
    // SAFETY: `audio` is one of the two media types this method accepts.
    match unsafe { AVCaptureDevice::authorizationStatusForMediaType(audio) } {
        AVAuthorizationStatus::NotDetermined => MicAuthorization::NotDetermined,
        AVAuthorizationStatus::Authorized => MicAuthorization::Authorized,
        AVAuthorizationStatus::Denied => MicAuthorization::Denied,
        _ => MicAuthorization::Restricted,
    }
}

/// Prompt when the user has not decided yet, and wait up to `timeout`.
/// A result of `NotDetermined` means the prompt is still unanswered.
///
/// macOS kills a process that asks without an embedded
/// `NSMicrophoneUsageDescription`.
pub fn request_access(timeout: Duration) -> MicAuthorization {
    let status = authorization_status();
    if status != MicAuthorization::NotDetermined {
        return status;
    }
    // SAFETY: reads an immutable framework constant.
    let Some(audio) = (unsafe { AVMediaTypeAudio }) else {
        return MicAuthorization::Restricted;
    };
    let (answered, answer) = mpsc::channel();
    // The receiver is gone after a timeout, so a late answer has no listener.
    let handler = RcBlock::new(move |_| {
        let _ = answered.send(());
    });
    // SAFETY: the framework copies the block, which owns a `Send` channel end and
    // may therefore run on any queue.
    unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &handler) };
    // Timeout and answer both end in a fresh read of the authoritative status.
    let _ = answer.recv_timeout(timeout);
    authorization_status()
}

/// What TCC can recognize a binary by after it is rebuilt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requirement {
    /// Consent survives rebuilds that satisfy this requirement.
    Stable(String),
    /// Tied to one exact build: every rebuild loses microphone consent.
    CdhashOnly,
    Unsigned,
}

/// Classify the combined output of `codesign -d -r-`. `None` if unrecognized.
pub fn parse_requirement(output: &str) -> Option<Requirement> {
    if output.contains("code object is not signed at all") {
        return Some(Requirement::Unsigned);
    }
    let requirement = output
        .lines()
        .find_map(|l| {
            l.trim_start_matches(['#', ' '])
                .strip_prefix("designated =>")
        })?
        .trim();
    // Quoted text is caller-chosen, such as an identifier containing "cdhash".
    let syntax: String = requirement.split('"').step_by(2).collect();
    let mut words = syntax.split_whitespace();
    if words.any(|w| matches!(w, "identifier" | "anchor" | "certificate")) {
        Some(Requirement::Stable(requirement.to_owned()))
    } else if syntax.contains("cdhash") {
        Some(Requirement::CdhashOnly)
    } else {
        None
    }
}

/// Inspect the designated requirement of an executable or bundle on disk.
pub fn codesign_requirement(path: &Path) -> io::Result<Requirement> {
    let output = Command::new("/usr/bin/codesign")
        .args(["-d", "-r-"])
        .arg(std::path::absolute(path)?)
        .output()?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    parse_requirement(&text).ok_or_else(|| {
        io::Error::other(format!(
            "codesign {}: unrecognized output: {}",
            output.status,
            text.trim()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirements_are_classified() {
        let developer_id = concat!(
            "Executable=/x/omnimic\n",
            "designated => identifier \"com.omnihid.omnimic\" and anchor apple generic ",
            "and certificate leaf[subject.OU] = ABCDE12345\n"
        );
        assert!(matches!(
            parse_requirement(developer_id),
            Some(Requirement::Stable(r)) if r.starts_with("identifier")
        ));
        for adhoc in [
            "# designated => cdhash H\"0123\"\n",
            "designated => cdhash H\"01\" or cdhash H\"02\"\n",
            "# designated => cdhash H\"identifier anchor\"\n",
        ] {
            assert_eq!(parse_requirement(adhoc), Some(Requirement::CdhashOnly));
        }
        assert!(matches!(
            parse_requirement("designated => identifier \"cdhash\"\n"),
            Some(Requirement::Stable(_))
        ));
        assert_eq!(
            parse_requirement("/x: code object is not signed at all\n"),
            Some(Requirement::Unsigned)
        );
        assert_eq!(parse_requirement("/x: No such file or directory"), None);
    }
    #[test]
    fn codesign_reads_real_binaries() {
        assert!(matches!(
            codesign_requirement(Path::new("/bin/ls")).unwrap(),
            Requirement::Stable(_)
        ));
        assert!(codesign_requirement(Path::new("/nonexistent")).is_err());
    }
}
