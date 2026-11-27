//! Line protocol of the on-phone call watcher (`CallWatcher.java`). One event per stdout line:
//!
//! ```text
//! READY                 listener registered (it reports the current state right after: usually IDLE)
//! RINGING <number>      incoming call is ringing
//! OFFHOOK <number>      a call is active — incoming answered, or outgoing dialled (outgoing reports OFFHOOK at
//!                       dial time, so whether the other side answered is only known from the call log duration)
//! IDLE                  no call
//! INFO <text>           diagnostics
//! ```
//! `<number>` may be empty (hidden number).

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhoneEvent {
    Ready,
    Ringing(String),
    Offhook(String),
    Idle,
    Info(String),
    /// Emitted by the PC side when a device stream starts (serial).
    Connected(String),
    /// Emitted by the PC side when the stream ends (reason).
    Disconnected(String),
}

/// Parses one line from the watcher. Unknown lines yield `None`.
pub fn parse_line(line: &str) -> Option<PhoneEvent> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (head, rest) = match line.split_once(' ') {
        Some((h, r)) => (h, r.trim()),
        None => (line.trim(), ""),
    };
    match head {
        "READY" => Some(PhoneEvent::Ready),
        "RINGING" => Some(PhoneEvent::Ringing(rest.to_string())),
        "OFFHOOK" => Some(PhoneEvent::Offhook(rest.to_string())),
        "IDLE" => Some(PhoneEvent::Idle),
        "INFO" => Some(PhoneEvent::Info(rest.to_string())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events() {
        assert_eq!(parse_line("READY"), Some(PhoneEvent::Ready));
        assert_eq!(parse_line("RINGING +905321234567\r\n"), Some(PhoneEvent::Ringing("+905321234567".into())));
        assert_eq!(parse_line("OFFHOOK "), Some(PhoneEvent::Offhook(String::new())));
        assert_eq!(parse_line("IDLE"), Some(PhoneEvent::Idle));
        assert_eq!(parse_line("INFO hello world"), Some(PhoneEvent::Info("hello world".into())));
        assert_eq!(parse_line("garbage"), None);
    }
}
