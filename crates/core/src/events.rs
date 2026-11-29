//! Run event naming shared by the worker (writer) and API (SSE reader) — doc 03 §7, doc 05 §3.

/// Capped Redis stream with the run's events (replay for SSE).
#[must_use]
pub fn stream_key(run_id: &str) -> String {
    format!("run:{run_id}:stream")
}

/// Live pub/sub channel of the run's events.
#[must_use]
pub fn events_channel(run_id: &str) -> String {
    format!("run:{run_id}:events")
}

/// Cancel signal channel (API → worker).
#[must_use]
pub fn control_channel(run_id: &str) -> String {
    format!("run:{run_id}:control")
}

/// Pattern the worker subscribes to for all runs' control messages.
pub const CONTROL_PATTERN: &str = "run:*:control";

/// Stream retention (doc 05 §3).
pub const STREAM_TTL_SECS: i64 = 86_400;
pub const STREAM_MAXLEN: usize = 1000;

/// Event types that end a run's stream.
pub const TERMINAL_EVENTS: [&str; 4] = [
    "run.completed",
    "run.failed",
    "run.cancelled",
    "run.timed_out",
];

/// Extract the run id from a control channel name.
#[must_use]
pub fn run_id_from_control(channel: &str) -> Option<&str> {
    channel.strip_prefix("run:")?.strip_suffix(":control")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(stream_key("run_1"), "run:run_1:stream");
        assert_eq!(
            run_id_from_control(&control_channel("run_1")),
            Some("run_1")
        );
        assert_eq!(run_id_from_control("run:x:events"), None);
    }
}
