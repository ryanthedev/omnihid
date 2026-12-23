use std::time::{Duration, Instant};
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    #[default]
    Unknown,
    Switching {
        from: u8,
        to: u8,
        since: Instant,
    },
    Rebooting,
    Active(u8),
}
#[derive(Default)]
pub struct SlotFsm {
    pub state: SlotState,
    pub ble_connected: bool,
}

fn number(s: &str) -> Option<(u8, &str)> {
    let (&digit, rest) = s.as_bytes().split_first()?;
    if !(b'0'..=b'3').contains(&digit)
        || rest
            .first()
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    Some((digit - b'0', &s[1..]))
}
fn after<'a>(line: &'a str, prefix: &str) -> Option<(u8, &'a str)> {
    number(line.split_once(prefix)?.1)
}
impl SlotFsm {
    /// The active slot may have changed unseen. A switch or reboot in progress stays in
    /// progress, which also keeps a locked route silent.
    pub fn lose_track(&mut self) {
        if let SlotState::Active(_) = self.state {
            self.state = SlotState::Unknown;
        }
        self.ble_connected = false;
    }
    pub fn feed(&mut self, line: &str, now: Instant) {
        use SlotState::*;
        if line.contains("forgetting all pairings")
            || line.contains("BOOT long press -- restarting")
            || line
                .split_once("rst:0x")
                .is_some_and(|(_, s)| s.starts_with(|c: char| c.is_ascii_hexdigit()))
        {
            self.state = Rebooting;
            self.ble_connected = false;
            return;
        }
        if let Some((from, rest)) = after(line, "switching slot ")
            && let Some((to, _)) = rest.strip_prefix(" -> ").and_then(number)
        {
            self.state = Switching {
                from,
                to,
                since: now,
            };
            self.ble_connected = false;
            return;
        }
        if line.contains("bond") || line.contains("protected") || line.contains("snapshot") {
            return;
        }
        let complete = after(line, "slot ").filter(|(_, s)| s.starts_with(" switch complete"));
        let init = after(
            line,
            "BLE HID adapter initialized (single-connection, slot ",
        )
        .filter(|(_, s)| s.starts_with(')'));
        if let Some((id, _)) = complete
            .or(init)
            .or_else(|| after(line, "booting into slot "))
            .or_else(|| after(line, "OmniHID ready — slot "))
        {
            self.state = Active(id);
            return;
        }
        let stable = matches!(self.state, Unknown | Active(_));
        if let Some((_, rest)) = line.split_once("BLE connected=")
            && let Some((flag, fields)) = rest.split_once(' ')
            && matches!(flag, "0" | "1")
            && let Some((id, _)) = fields
                .split_whitespace()
                .find_map(|w| w.strip_prefix("slot=").and_then(number))
        {
            self.ble_connected = flag == "1";
            let heal = matches!(self.state,Switching{to,since,..} if id==to && now.saturating_duration_since(since)>=Duration::from_secs(3));
            if self.ble_connected && (stable || heal) {
                self.state = Active(id);
            }
        } else if stable
            && let Some((_, name)) = line.split_once("advertising as 'OmniHID ")
            && let Some((id, rest)) = after(name, "' (slot ")
            && rest.starts_with(')')
        {
            self.state = Active(id);
        }
    }
}
