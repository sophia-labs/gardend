//! A length of time as a person types it (`30d`, `12h`). Compiled for the desktop app and for
//! gardend alike: the door's `/me/api-keys` reads an expiry this way, and so does `gardend token`.

/// `--expires`: a number and a unit, `s`, `m`, `h` or `d` (a bare number is
/// days, as `--expires-days`).
pub(crate) fn parse_duration_seconds(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let (number, unit) = match text.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((at, _)) => text.split_at(at),
        None => (text, "d"),
    };
    let number: u64 = number
        .parse()
        .map_err(|_| format!("--expires {text:?}: give a number and s, m, h or d (e.g. 30d)"))?;
    let unit = match unit.trim() {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        other => {
            return Err(format!(
                "--expires {text:?}: unknown unit {other:?} (s, m, h or d)"
            ))
        }
    };
    Ok(number.saturating_mul(unit))
}
