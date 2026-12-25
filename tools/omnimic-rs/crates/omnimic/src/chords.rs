//! The microphone chords of the OmniHID keyboard, which the firmware prints in the slot log.
use crate::control::Action;

/// What a line of the slot log asks for, if the firmware printed it for a chord. Anything
/// that is not exactly such a line, such as a cut one or a note that quotes it, is `None`.
pub fn parse(line: &str) -> Option<Action> {
    let line = strip_stamp(line);
    let command = strip_esp_prefix(line)
        .unwrap_or(line)
        .strip_prefix("OMNIMIC cmd=")?;
    match command {
        "follow" => Some(Action::Follow),
        "mute-toggle" => Some(Action::ToggleMute),
        _ => match command.strip_prefix("pin slot=")?.as_bytes() {
            [digit @ b'0'..=b'3'] => Some(Action::Pin(digit - b'0')),
            _ => None,
        },
    }
}
/// `serial_log.py` puts `HH:MM:SS.mmm` and two spaces before each line.
fn strip_stamp(line: &str) -> &str {
    let stamped = line.split_once("  ").filter(|(stamp, _)| {
        stamp.len() == 12
            && stamp.bytes().enumerate().all(|(i, b)| match i {
                2 | 5 => b == b':',
                8 => b == b'.',
                _ => b.is_ascii_digit(),
            })
    });
    stamped.map_or(line, |(_, rest)| rest)
}
/// ESP-IDF's level, time and tag: `I (12345) omnihid: `.
fn strip_esp_prefix(line: &str) -> Option<&str> {
    let (time, rest) = line
        .strip_prefix(['E', 'W', 'I', 'D', 'V'])?
        .strip_prefix(" (")?
        .split_once(") ")?;
    let (tag, message) = rest.split_once(": ")?;
    let word = |s: &str, ok: fn(u8) -> bool| !s.is_empty() && s.bytes().all(ok);
    let named = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
    (word(time, |b| b.is_ascii_digit()) && word(tag, named)).then_some(message)
}
