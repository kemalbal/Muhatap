//! Phone number normalisation and matching.

use std::sync::OnceLock;

use regex::Regex;

/// Shortest digit string treated as a phone number (anything shorter is a service number).
const MIN_DIGITS: usize = 7;
/// Longest E.164 number.
const MAX_DIGITS: usize = 15;

/// Only the digits of `s` ("+90 (532) 123-45-67" → "905321234567").
pub fn digits(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// Removes a caller-ID prefix (`#31#` hides the number, `*31#` shows it) before a number is normalised.
///
/// The phone's call watcher keeps only digits and `+`, so `#31#05321234567` arrives as `3105321234567`; that form
/// (`31` or `30`, a trunk `0`, ten digits, no `+`) is recognised too. No real number is written like that: a foreign
/// number starting with 31 (the Netherlands) would carry `+` or `00`.
fn without_clir_prefix(s: &str) -> &str {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.len() >= 4
        && matches!(bytes[0], b'*' | b'#')
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
        && bytes[3] == b'#'
    {
        return &s[4..];
    }
    let flattened = bytes.len() == 13 && bytes.iter().all(u8::is_ascii_digit);
    if flattened && (s.starts_with("310") || s.starts_with("300")) { &s[2..] } else { s }
}

/// A number split into country code and national significant number.
struct Parsed {
    /// Country code of the number ("" when it is a foreign number whose code is kept inside `national`).
    cc: String,
    /// National significant number without the trunk "0".
    national: String,
}

fn parse(s: &str, default_cc: &str) -> Option<Parsed> {
    let s = without_clir_prefix(s);
    let all = digits(s);
    if all.len() < MIN_DIGITS {
        return None;
    }
    let international = s.trim_start().starts_with('+') || all.starts_with("00");
    let d = all.strip_prefix("00").unwrap_or(&all);
    let cc = default_cc.trim().trim_start_matches('+');
    let has_cc = !cc.is_empty() && d.starts_with(cc);

    if international && !has_cc {
        // A foreign number: its country code is unknown to us, keep every digit.
        return (d.len() <= MAX_DIGITS).then(|| Parsed { cc: String::new(), national: d.to_string() });
    }
    // Without "+"/"00" a leading country code only counts when the rest is long enough to be a national number.
    let strip_cc = has_cc && (international || d.len() >= cc.len() + 10);
    let rest = if strip_cc { &d[cc.len()..] } else { d };
    let rest = rest.strip_prefix('0').unwrap_or(rest);
    if rest.len() < MIN_DIGITS || rest.len() > MAX_DIGITS {
        return None;
    }
    Some(Parsed { cc: cc.to_string(), national: rest.to_string() })
}

/// Matching key: the national significant number. Two spellings of the same number give the same key
/// ("+90 532 123 45 67", "05321234567", "5321234567" → "5321234567"). Strips a leading "00", the default country
/// code and a trunk "0". Returns an empty string for inputs with fewer than 7 digits.
pub fn key(s: &str, default_cc: &str) -> String {
    parse(s, default_cc).map(|p| p.national).unwrap_or_default()
}

/// E.164 form ("+905321234567") or `None` when the input has too few digits.
pub fn to_e164(s: &str, default_cc: &str) -> Option<String> {
    parse(s, default_cc).map(|p| format!("+{}{}", p.cc, p.national))
}

/// Human-friendly form. Turkish numbers use their familiar national spelling ("0532 111 22 33", "0850 222 11 11",
/// "444 1 234"); foreign numbers stay in E.164. Files keep E.164 ([`to_e164`]).
pub fn display(s: &str, default_cc: &str) -> String {
    let Some(p) = parse(s, default_cc) else {
        return s.trim().to_string();
    };
    let n = &p.national;
    // Every ten-digit Turkish number (landline 2xx-4xx, mobile 5xx, 0800/0850, 0900) is written "0532 111 22 33".
    if p.cc == "90" && n.len() == 10 {
        format!("0{} {} {} {}", &n[0..3], &n[3..6], &n[6..8], &n[8..10])
    } else if p.cc == "90" && n.len() == 7 && n.starts_with("444") {
        format!("{} {} {}", &n[0..3], &n[3..4], &n[4..7])
    } else {
        format!("+{}{}", p.cc, n)
    }
}

/// Every phone-number-looking substring of free text (the phone cell and "other phones" columns), in order.
///
/// A cell often holds several numbers ("0532 123 45 67 / 0533 111 22 33", "… veya …", one per line), and each
/// becomes its own number; the first one is the one dialled. The text is cut at `/ , ; |`, line breaks, a dash
/// with spaces around it, and the words "veya" / "or". Numbers still run together after that
/// ("05321234567 05331112233") are cut at Turkish national lengths (see [`split_run`]). A WhatsApp ID
/// ([`whatsapp_ids`]) is not a number: its digits would dial a stranger.
pub fn find_numbers(text: &str) -> Vec<String> {
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    static SEPARATOR: OnceLock<Regex> = OnceLock::new();
    let number = NUMBER.get_or_init(|| Regex::new(r"\+?\d(?:[\d ().-]*\d)?").expect("valid number regex"));
    let separator = SEPARATOR
        .get_or_init(|| Regex::new(r"(?i)(?:[/,;|\r\n]+|\s+[–—-]\s+|\b(?:veya|or)\b)").expect("valid separator regex"));
    let text = whatsapp_id_pattern().replace_all(text, "/");
    separator
        .split(&text)
        .flat_map(|part| number.find_iter(part))
        .flat_map(|m| {
            let m = m.as_str().trim();
            if digits(m).len() > MAX_DIGITS { split_run(m) } else { vec![m.to_string()] }
        })
        .filter(|m| (MIN_DIGITS..=MAX_DIGITS + 2).contains(&digits(m).len()))
        .collect()
}

fn whatsapp_id_pattern() -> &'static Regex {
    static ID: OnceLock<Regex> = OnceLock::new();
    ID.get_or_init(|| Regex::new(r"(?i)\b\d{6,24}@lid\b").expect("valid WhatsApp id regex"))
}

/// WhatsApp IDs in free text (`100000000000001@lid`), in order. WhatsApp gives such an ID instead of the number in a
/// chat whose number it hides (one that began from an ad, or with someone who hides their number); the chat can be
/// written to through it, but it is not a phone number and no link opens that chat.
pub fn whatsapp_ids(text: &str) -> Vec<String> {
    whatsapp_id_pattern().find_iter(text).map(|m| m.as_str().to_ascii_lowercase()).collect()
}

/// Digits of one Turkish number written the way `start` begins: `+90…`/`90…` 12, `0090…` 14, `0…` 11, else 10.
/// A `444` number has seven national digits ("444 1 234", "0444 1 234", "+90 444 1 234").
fn national_len(start: &str) -> usize {
    let d = digits(start);
    let (prefix, national) = if let Some(rest) = d.strip_prefix("0090") {
        (4, rest)
    } else if start.starts_with('+') || d.starts_with("90") {
        // A foreign "+…" number counts as twelve digits (where a new number may begin, see `split_run`); only "+90"
        // can be followed by a 444 number.
        (2, d.strip_prefix("90").unwrap_or(""))
    } else if let Some(rest) = d.strip_prefix('0') {
        (1, rest)
    } else {
        (0, d.as_str())
    };
    prefix + if national.starts_with("444") { 7 } else { 10 }
}

/// Cuts a run of several numbers into numbers of national length. The run's own spacing is kept where the groups
/// add up to whole numbers; otherwise the digits are cut.
///
/// A group that would overshoot the length and visibly starts a new number (`0…` or `+…`) after at least
/// [`MIN_DIGITS`] digits closes the number before it ("444 1 234 0532 123 45 67"). A foreign number (`+…` but not
/// `+90`) has no length we know: it takes groups until such a group, until one that would make it longer than
/// [`MAX_DIGITS`] ("+49 151 23456789 0532 123 45 67"), or, past twelve digits, until the groups left make whole
/// Turkish numbers written without their `0` ("+44 7911 123456 532 123 45 67", "+44 7911 123456 444 1 234").
fn split_run(run: &str) -> Vec<String> {
    let foreign = |current: &[&str]| current.first().is_some_and(|g| g.starts_with('+') && !g[1..].starts_with("90"));
    let groups: Vec<&str> = run.split_whitespace().collect();
    let mut out = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut count = 0;
    for (i, &group) in groups.iter().enumerate() {
        let n = digits(group).len();
        let starts_number = group.starts_with('0') || group.starts_with('+');
        let past_len = count + n > national_len(&current.join(""));
        let foreign_ends = foreign(&current)
            && (count + n > MAX_DIGITS || (!starts_number && past_len && whole_turkish(&groups[i..])));
        if count >= MIN_DIGITS && ((starts_number && past_len) || foreign_ends) {
            out.push(current.join(" "));
            current.clear();
            count = 0;
        }
        current.push(group);
        count += n;
        if foreign(&current) {
            if count > MAX_DIGITS {
                return split_digits(run);
            }
            continue;
        }
        let want = national_len(&current.join(""));
        if count == want {
            out.push(current.join(" "));
            current.clear();
            count = 0;
        } else if count > want {
            return split_digits(run);
        }
    }
    if !current.is_empty() {
        out.push(current.join(" "));
    }
    out
}

/// Whether `groups` cut into Turkish numbers each exactly as long as [`national_len`] says.
fn whole_turkish(groups: &[&str]) -> bool {
    split_run(&groups.join(" ")).iter().all(|n| digits(n).len() == national_len(n))
}

/// Like [`split_run`], on the bare digits (and a leading `+`).
fn split_digits(run: &str) -> Vec<String> {
    let mut rest = run.trim_start();
    let mut plus = rest.starts_with('+');
    let all = digits(rest);
    rest = &all;
    let mut out = Vec::new();
    while !rest.is_empty() {
        let shown = if plus { format!("+{rest}") } else { rest.to_string() };
        let take = national_len(&shown).min(rest.len());
        out.push(if plus { format!("+{}", &rest[..take - 1]) } else { rest[..take].to_string() });
        rest = &rest[if plus { take - 1 } else { take }..];
        plus = false;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A WhatsApp ID (`…@lid`) is not a phone number, however many digits it has.
    #[test]
    fn a_whatsapp_id_is_no_number() {
        assert!(find_numbers("WhatsApp 100000000000001@lid").is_empty());
        assert_eq!(find_numbers("100000000000001@lid / 0532 111 22 33"), vec!["0532 111 22 33".to_string()]);
        assert_eq!(
            whatsapp_ids("WhatsApp 100000000000001@LID, 12345678@lid"),
            vec!["100000000000001@lid".to_string(), "12345678@lid".to_string()]
        );
        assert!(whatsapp_ids("0532 111 22 33").is_empty());
        assert!(whatsapp_ids("mail@lidya.com").is_empty());
    }

    #[test]
    fn key_spellings_agree() {
        for s in [
            "+90 532 123 45 67",
            "0532 123 45 67",
            "5321234567",
            "00905321234567",
            "905321234567",
            "+90 0532 123 45 67",
        ] {
            assert_eq!(key(s, "90"), "5321234567", "{s}");
        }
        assert_eq!(key("(0332) 123-4567", "90"), "3321234567");
    }

    #[test]
    fn short_and_empty() {
        assert_eq!(key("", "90"), "");
        assert_eq!(key("112", "90"), "");
        assert_eq!(key("444 0 12", "90"), "");
        assert_eq!(to_e164("155", "90"), None);
        assert_eq!(display("112", "90"), "112");
    }

    #[test]
    fn e164_and_display() {
        assert_eq!(to_e164("0532 123 45 67", "90").as_deref(), Some("+905321234567"));
        assert_eq!(display("+905321234567", "90"), "0532 123 45 67");
        assert_eq!(display("(0332) 123-4567", "90"), "0332 123 45 67");
        assert_eq!(display("+44 20 7946 0958", "90"), "+442079460958");
        assert_eq!(to_e164("+44 20 7946 0958", "90").as_deref(), Some("+442079460958"));
        assert_eq!(display("+908502221111", "90"), "0850 222 11 11");
        assert_eq!(display("+904441234", "90"), "444 1 234");
        assert_eq!(key("#31#0532 123 45 67", "90"), "5321234567");
        assert_eq!(to_e164("*31#0532 123 45 67", "90").as_deref(), Some("+905321234567"));
    }

    #[test]
    fn finds_numbers_in_text() {
        let found = find_numbers("Ali 0532 123 45 67, eşi: +90 (332) 123-45-67 / dahili 12 / 555");
        assert_eq!(found, vec!["0532 123 45 67", "+90 (332) 123-45-67"]);
        assert!(find_numbers("").is_empty());
        assert_eq!(find_numbers("5321234567"), vec!["5321234567"]);
        assert_eq!(find_numbers("0532 123 45 67 / 0533 111 22 33"), vec!["0532 123 45 67", "0533 111 22 33"]);
        assert_eq!(
            find_numbers("0532 123 45 67 veya 0533 111 22 33; 0312 000 00 01\nor +90 850 000 00 02"),
            vec!["0532 123 45 67", "0533 111 22 33", "0312 000 00 01", "+90 850 000 00 02"]
        );
        assert_eq!(find_numbers("05321234567  05331112233"), vec!["05321234567", "05331112233"]);
        assert_eq!(find_numbers("05321234567 05331112233"), vec!["05321234567", "05331112233"]);
        assert_eq!(
            find_numbers("0532 123 45 67 0533 111 22 33"),
            vec!["0532 123 45 67", "0533 111 22 33"],
            "two numbers with nothing between them but a space"
        );
        assert_eq!(find_numbers("+905321234567 5331112233"), vec!["+905321234567", "5331112233"]);
        assert_eq!(find_numbers("053212345670533111223"), vec!["05321234567", "0533111223"]);
        assert_eq!(find_numbers("0532 123 45 67 – 0533 111 22 33"), vec!["0532 123 45 67", "0533 111 22 33"]);
        // A stray double space inside one number does not cut it.
        assert_eq!(find_numbers("0532 123  45 67"), vec!["0532 123  45 67"]);
        // A dash without spaces belongs to the number.
        assert_eq!(find_numbers("0532-123-45-67"), vec!["0532-123-45-67"]);
    }

    #[test]
    fn a_444_or_foreign_number_running_into_another_is_cut_where_it_ends() {
        assert_eq!(find_numbers("444 1 234 0532 123 45 67"), vec!["444 1 234", "0532 123 45 67"]);
        assert_eq!(find_numbers("444 1 234 532 123 45 67"), vec!["444 1 234", "532 123 45 67"]);
        assert_eq!(find_numbers("0444 1 234 0532 123 45 67"), vec!["0444 1 234", "0532 123 45 67"]);
        assert_eq!(find_numbers("+90 444 1 234 0532 123 45 67"), vec!["+90 444 1 234", "0532 123 45 67"]);
        assert_eq!(find_numbers("44412340532123 4567"), vec!["4441234", "05321234567"]);
        assert_eq!(find_numbers("+49 30 123456 0532 123 45 67"), vec!["+49 30 123456", "0532 123 45 67"]);
        // Phone note 7: a foreign number longer than twelve digits is not cut inside its own groups.
        assert_eq!(find_numbers("+49 151 23456789 0532 123 45 67"), vec!["+49 151 23456789", "0532 123 45 67"]);
        assert_eq!(find_numbers("+49 151 23456789 532 123 45 67"), vec!["+49 151 23456789", "532 123 45 67"]);
        assert_eq!(find_numbers("+44 20 7946 0958 0532 123 45 67"), vec!["+44 20 7946 0958", "0532 123 45 67"]);
        // Phone check 3: past twelve digits a foreign number ends where the rest makes whole Turkish numbers, also
        // ones written without their 0 and 444 numbers.
        assert_eq!(find_numbers("+44 7911 123456 532 123 45 67"), vec!["+44 7911 123456", "532 123 45 67"]);
        assert_eq!(find_numbers("+44 7911 123456 444 1 234"), vec!["+44 7911 123456", "444 1 234"]);
        assert_eq!(find_numbers("+1 212 555 0123 532 123 45 67"), vec!["+1 212 555 0123", "532 123 45 67"]);
        let two = find_numbers("+44 7911 123456 532 123 45 67 533 111 22 33");
        assert_eq!(two, vec!["+44 7911 123456", "532 123 45 67", "533 111 22 33"]);
        // A group that does not make a whole Turkish number stays with the foreign number.
        let found = find_numbers("+49 30 1234 5678 90 0532 123 45 67");
        assert_eq!(found, vec!["+49 30 1234 5678 90", "0532 123 45 67"]);
        let keys: Vec<String> = find_numbers("444 1 234 0532 123 45 67").iter().map(|n| key(n, "90")).collect();
        assert_eq!(keys, ["4441234", "5321234567"]);
    }

    #[test]
    fn several_numbers_in_one_cell_each_get_a_key() {
        let keys: Vec<String> = find_numbers("0532 123 45 67 / 0533 111 22 33").iter().map(|n| key(n, "90")).collect();
        assert_eq!(keys, ["5321234567", "5331112233"]);
    }

    #[test]
    fn caller_id_prefix_is_ignored() {
        // The watcher keeps only digits and "+": "#31#0532…" arrives as "310532…".
        assert_eq!(key("3105321234567", "90"), "5321234567");
        assert_eq!(key("3005321234567", "90"), "5321234567");
        assert_eq!(to_e164("#31#05321234567", "90").as_deref(), Some("+905321234567"));
        // A Dutch number keeps its digits.
        assert_eq!(to_e164("+31 20 123 4567", "90").as_deref(), Some("+31201234567"));
    }

    #[test]
    fn turkish_numbers_are_shown_nationally() {
        assert_eq!(display("+902121234567", "90"), "0212 123 45 67");
        assert_eq!(display("+908002221111", "90"), "0800 222 11 11");
        assert_eq!(display("+909001112233", "90"), "0900 111 22 33");
        assert_eq!(display("4441234", "90"), "444 1 234");
        assert_eq!(to_e164("0850 222 11 11", "90").as_deref(), Some("+908502221111"), "files keep E.164");
    }
}
