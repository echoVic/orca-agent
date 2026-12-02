/// Format a duration in minutes using the wording shared by the alarm notice,
/// Schedule, and the alarm tool row.
pub fn format_alarm_minutes(minutes: i64) -> String {
    if minutes < 120 {
        format!("{minutes} min")
    } else {
        format!("{} h {} min", minutes / 60, minutes % 60)
    }
}

/// Derive a row label for the documented alarm argument shapes. The wire name
/// is unreserved, so callers keep their old target for other shapes.
pub fn alarm_row_target(name: &str, raw_arguments: &str) -> Option<String> {
    if name != "alarm" {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(raw_arguments).ok()?;
    let args = value.as_object()?;
    match (args.get("action")?.as_str()?, args.len()) {
        ("set", 3) => {
            let note = args.get("note")?.as_str()?;
            let timing = if let Some(minutes) = args.get("in_minutes") {
                format!("in {}", format_alarm_minutes(minutes.as_i64()?))
            } else {
                format!("at {}", args.get("at")?.as_str()?)
            };
            let note = note.split_whitespace().collect::<Vec<_>>().join(" ");
            Some(format!("{timing} · {note}"))
        }
        ("cancel", 2) => Some(format!("cancel {}", args.get("id")?.as_str()?)),
        ("list", 1) => Some("list".to_owned()),
        _ => None,
    }
}
