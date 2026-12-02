//! Pure Rust DateTime formatting behind a bounded C ABI. Luau userdata and
//! errors stay in the native binding; this module only converts values and bytes.
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(not(feature = "rust-host"))]
use std::sync::Once;

const MAX_FORMAT_BYTES: usize = 4096;
const MAX_LOCALE_BYTES: usize = 32;
const MAX_OUTPUT_BYTES: usize = 65_536;
const INVALID_ARGUMENT: i32 = -1;
const INVALID_FORMAT: i32 = -2;
const UNSUPPORTED_LOCALE: i32 = -3;
const OUTPUT_TOO_LARGE: i32 = -4;
const INVALID_DATETIME: i32 = -5;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateTimeParts {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub millisecond: u32,
    pub offset_seconds: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateTimeFormatError {
    InvalidFormat,
    UnsupportedLocale,
    OutputTooLarge,
    InvalidDateTime,
}

impl DateTimeParts {
    fn valid(self) -> bool {
        (1400..=9999).contains(&self.year)
            && (1..=12).contains(&self.month)
            && (1..=days_in_month(self.year, self.month)).contains(&self.day)
            && self.hour < 24
            && self.minute < 60
            && self.second < 60
            && self.millisecond < 1000
    }
}

pub fn format_datetime(
    parts: DateTimeParts,
    format: &[u8],
    locale: &[u8],
) -> Result<Vec<u8>, DateTimeFormatError> {
    if !parts.valid() {
        return Err(DateTimeFormatError::InvalidDateTime);
    }
    if format.len() > MAX_FORMAT_BYTES {
        return Err(DateTimeFormatError::InvalidFormat);
    }
    let Some(locale) = (locale.len() <= MAX_LOCALE_BYTES)
        .then(|| english_locale(locale))
        .flatten()
    else {
        return Err(DateTimeFormatError::UnsupportedLocale);
    };
    // Roblox's own format strings ("YYYY-MM-DD", "LL LTS") have no '%'. The
    // strftime tokens below are kept for the callers that already use them.
    if !format.contains(&b'%') {
        let mut out = Vec::with_capacity(format.len().min(256) + 16);
        append_roblox_format(&mut out, format, parts, &LocaleConfig::builtin(locale), 0)?;
        return Ok(out);
    }
    let days = days_from_civil(parts.year, parts.month, parts.day);
    let weekday = (days + 4).rem_euclid(7) as usize;
    let year_day = days - days_from_civil(parts.year, 1, 1);
    let unix = days * 86_400
        + i64::from(parts.hour) * 3600
        + i64::from(parts.minute) * 60
        + i64::from(parts.second)
        - i64::from(parts.offset_seconds);
    let mut out = Vec::with_capacity(format.len().min(256));
    let mut at = 0;
    while at < format.len() {
        if format[at] != b'%' {
            out.push(format[at]);
            at += 1;
        } else {
            at += 1;
            if at == format.len() {
                return Err(DateTimeFormatError::InvalidFormat);
            }
            append_token(&mut out, format[at], parts, weekday, year_day, unix)?;
            at += 1;
        }
        if out.len() > MAX_OUTPUT_BYTES {
            return Err(DateTimeFormatError::OutputTooLarge);
        }
    }
    Ok(out)
}

/// `DateTime:FormatUniversalTime` / `FormatLocalTime`: Roblox's tokens only
/// ('%' is plain text), with Roblox's locale configs (see `roblox_locale`).
pub fn format_roblox(
    parts: DateTimeParts,
    format: &[u8],
    locale: &[u8],
) -> Result<Vec<u8>, DateTimeFormatError> {
    if !parts.valid() {
        return Err(DateTimeFormatError::InvalidDateTime);
    }
    if format.len() > MAX_FORMAT_BYTES {
        return Err(DateTimeFormatError::InvalidFormat);
    }
    let locale = roblox_locale(locale);
    let mut out = Vec::with_capacity(format.len().min(256) + 16);
    append_roblox_format(&mut out, format, parts, &locale, 0)?;
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Locale {
    /// "January 2, 2020 1:25 PM"
    EnUs,
    /// "2 January 2020 13:25"
    EnGb,
}

fn english_locale(locale: &[u8]) -> Option<Locale> {
    let is = |name: &[u8]| locale.eq_ignore_ascii_case(name);
    if is(b"en") || is(b"en-us") || is(b"en_us") {
        Some(Locale::EnUs)
    } else if is(b"en-gb") || is(b"en_gb") {
        Some(Locale::EnGb)
    } else {
        None
    }
}

const WEEKDAY_NAMES: [&str; 7] = [
    "Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday",
];
const MONTH_NAMES: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September",
    "October", "November", "December",
];

/// The tokens of `DateTime:FormatUniversalTime` and `FormatLocalTime`, longest
/// first so that "MMMM" is not read as "MM" twice.
const ROBLOX_TOKENS: [&str; 37] = [
    "YYYY", "MMMM", "DDDD", "dddd", "LLLL", "llll", "MMM", "DDD", "ddd", "SSS", "LTS", "LLL",
    "lll", "YY", "MM", "DD", "dd", "HH", "hh", "mm", "ss", "SS", "LT", "LL", "ll", "M", "D", "d",
    "H", "h", "m", "s", "S", "A", "a", "L", "l",
];

/// The long-format tokens a locale config defines.
const LONG_FORMAT_TOKENS: [&str; 10] = ["LT", "LTS", "L", "LL", "LLL", "LLLL", "l", "ll", "lll", "llll"];

/// A locale's names and formats: Roblox's
/// `configs/DateTimeLocaleConfigs/<locale>.json` (moment.js style).
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocaleConfig {
    months: [String; 12],
    months_short: [String; 12],
    weekdays: [String; 7],
    weekdays_short: [String; 7],
    weekdays_min: [String; 7],
    long_date_format: HashMap<String, String>,
    meridiem: Vec<Meridiem>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meridiem {
    /// Time of day as hhmm from which this marker applies.
    start_from: u32,
    lower_case: String,
    upper_case: String,
}

impl LocaleConfig {
    /// Rove's own en-us/en-gb tables, used when no Roblox content is installed.
    fn builtin(locale: Locale) -> Arc<Self> {
        static EN_US: OnceLock<Arc<LocaleConfig>> = OnceLock::new();
        static EN_GB: OnceLock<Arc<LocaleConfig>> = OnceLock::new();
        let formats: [&str; 10] = match locale {
            Locale::EnUs => [
                "h:mm A",
                "h:mm:ss A",
                "MM/DD/YYYY",
                "MMMM D, YYYY",
                "MMMM D, YYYY h:mm A",
                "dddd, MMMM D, YYYY h:mm A",
                "M/D/YYYY",
                "MMM D, YYYY",
                "MMM D, YYYY h:mm A",
                "ddd, MMM D, YYYY h:mm A",
            ],
            Locale::EnGb => [
                "HH:mm",
                "HH:mm:ss",
                "DD/MM/YYYY",
                "D MMMM YYYY",
                "D MMMM YYYY HH:mm",
                "dddd, D MMMM YYYY HH:mm",
                "D/M/YYYY",
                "D MMM YYYY",
                "D MMM YYYY HH:mm",
                "ddd, D MMM YYYY HH:mm",
            ],
        };
        let build = || {
            let marker = |start_from, text: &str| Meridiem {
                start_from,
                lower_case: text.to_ascii_lowercase(),
                upper_case: text.to_owned(),
            };
            Arc::new(LocaleConfig {
                months: MONTH_NAMES.map(str::to_owned),
                months_short: MONTH_NAMES.map(|name| name[..3].to_owned()),
                weekdays: WEEKDAY_NAMES.map(str::to_owned),
                weekdays_short: WEEKDAY_NAMES.map(|name| name[..3].to_owned()),
                weekdays_min: WEEKDAY_NAMES.map(|name| name[..2].to_owned()),
                long_date_format: LONG_FORMAT_TOKENS
                    .iter()
                    .zip(formats)
                    .map(|(token, format)| ((*token).to_owned(), format.to_owned()))
                    .collect(),
                meridiem: vec![marker(0, "AM"), marker(1200, "PM")],
            })
        };
        match locale {
            Locale::EnUs => EN_US.get_or_init(build),
            Locale::EnGb => EN_GB.get_or_init(build),
        }
        .clone()
    }

    fn meridiem(&self, hour: u32, minute: u32) -> &Meridiem {
        let time = hour * 100 + minute;
        self.meridiem
            .iter()
            .rev()
            .find(|marker| marker.start_from <= time)
            .unwrap_or(&self.meridiem[0])
    }
}

/// Roblox's locale configs under the content root, parsed on first use.
struct ContentLocales {
    dir: PathBuf,
    /// File stems present in the directory, so unknown names cost nothing.
    available: HashSet<String>,
    loaded: Mutex<HashMap<String, Option<Arc<LocaleConfig>>>>,
}

const MAX_LOCALE_CONFIG_BYTES: u64 = 64 * 1024;

impl ContentLocales {
    fn get() -> Option<&'static Self> {
        static CONTENT: OnceLock<Option<ContentLocales>> = OnceLock::new();
        CONTENT
            .get_or_init(|| {
                let root = crate::engine_services::local_text::default_content_root()?;
                Self::open(root.join("configs/DateTimeLocaleConfigs"))
            })
            .as_ref()
    }

    fn open(dir: PathBuf) -> Option<Self> {
        let available = std::fs::read_dir(&dir)
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                Some(name.strip_suffix(".json")?.to_owned())
            })
            .collect();
        Some(Self {
            dir,
            available,
            loaded: Mutex::new(HashMap::new()),
        })
    }

    fn config(&self, name: &str) -> Option<Arc<LocaleConfig>> {
        if !self.available.contains(name) {
            return None;
        }
        let mut loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        loaded
            .entry(name.to_owned())
            .or_insert_with(|| {
                let mut bytes = Vec::new();
                std::fs::File::open(self.dir.join(format!("{name}.json")))
                    .ok()?
                    .take(MAX_LOCALE_CONFIG_BYTES)
                    .read_to_end(&mut bytes)
                    .ok()?;
                let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
                let config: LocaleConfig = serde_json::from_slice(bytes).ok()?;
                (!config.meridiem.is_empty()).then(|| Arc::new(config))
            })
            .clone()
    }
}

/// The configs Roblox ships in `content/configs/DateTimeLocaleConfigs`, used
/// to tell which names load when the content folder is not installed.
const ROBLOX_LOCALE_NAMES: [&str; 25] = [
    "ar-001", "de-de", "en-150", "en-au", "en-ca", "en-gb", "en-nz", "en-us", "es-es", "es-mx",
    "fr-ca", "fr-fr", "it-it", "ja-jp", "ko-kr", "nl-nl", "pt-br", "pt-pt", "ru-ru", "zh-cjv",
    "zh-cn", "zh-hans", "zh-hant", "zh-hk", "zh-tw",
];

/// When `locale` (already cut at NUL) has no config, the name Roblox puts in
/// its "Error in loading DateTimeLocaleConfig file of <name>" log line: the
/// bytes with ASCII letters lowercased and '_' read as '-' (checked on a
/// Roblox server: "QQ_qq" is "qq-qq", "" and " " are reported as they are).
/// `None` when the locale loads.
pub fn missing_locale_name(locale: &[u8]) -> Option<Vec<u8>> {
    let name: Vec<u8> = locale
        .iter()
        .map(|&byte| match byte.to_ascii_lowercase() {
            b'_' => b'-',
            byte => byte,
        })
        .collect();
    let loads = std::str::from_utf8(&name)
        .ok()
        .filter(|name| {
            name.len() <= MAX_LOCALE_BYTES
                && name.bytes().all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        })
        .is_some_and(|name| match ContentLocales::get() {
            Some(content) => content.available.contains(name),
            None => ROBLOX_LOCALE_NAMES.contains(&name),
        });
    (!loads).then_some(name)
}

/// The config `FormatUniversalTime`/`FormatLocalTime` use for `locale`: Roblox
/// lowercases the name, reads '_' as '-' and loads
/// `configs/DateTimeLocaleConfigs/<name>.json`; a name without a config
/// ("de", "xx", "") formats as en-us. Without Roblox content, Rove's own en-us
/// and en-gb tables stand in.
fn roblox_locale(locale: &[u8]) -> Arc<LocaleConfig> {
    let name: Option<String> = (locale.len() <= MAX_LOCALE_BYTES)
        .then(|| {
            locale
                .iter()
                .map(|&byte| match byte.to_ascii_lowercase() {
                    b'_' => Some('-'),
                    byte @ (b'a'..=b'z' | b'0'..=b'9' | b'-') => Some(char::from(byte)),
                    _ => None,
                })
                .collect()
        })
        .flatten();
    if let Some(content) = ContentLocales::get() {
        if let Some(config) = name
            .and_then(|name| content.config(&name))
            .or_else(|| content.config("en-us"))
        {
            return config;
        }
    }
    LocaleConfig::builtin(english_locale(locale).unwrap_or(Locale::EnUs))
}

fn append_roblox_format(
    out: &mut Vec<u8>,
    format: &[u8],
    parts: DateTimeParts,
    locale: &LocaleConfig,
    depth: u8,
) -> Result<(), DateTimeFormatError> {
    let days = days_from_civil(parts.year, parts.month, parts.day);
    let weekday = (days + 4).rem_euclid(7) as usize;
    let year_day = days - days_from_civil(parts.year, 1, 1) + 1;
    let month = parts.month as usize - 1;
    let hour12 = match parts.hour % 12 {
        0 => 12,
        value => value,
    };
    let mut at = 0;
    while at < format.len() {
        if out.len() > MAX_OUTPUT_BYTES {
            return Err(DateTimeFormatError::OutputTooLarge);
        }
        // "[text]" is copied as it is; an unclosed "[" makes the rest of
        // the format plain text.
        if format[at] == b'[' {
            if let Some(end) = format[at + 1..].iter().position(|&byte| byte == b']') {
                out.extend_from_slice(&format[at + 1..at + 1 + end]);
                at += end + 2;
                continue;
            }
            out.extend_from_slice(&format[at + 1..]);
            break;
        }
        let rest = &format[at..];
        let Some(token) = ROBLOX_TOKENS
            .iter()
            .copied()
            .find(|token| rest.starts_with(token.as_bytes()))
        else {
            out.push(format[at]);
            at += 1;
            continue;
        };
        at += token.len();
        if LONG_FORMAT_TOKENS.contains(&token) {
            // Expansions hold only plain tokens, so one level is all there is.
            if let (0, Some(expansion)) = (depth, locale.long_date_format.get(token)) {
                append_roblox_format(out, expansion.as_bytes(), parts, locale, 1)?;
            }
            continue;
        }
        let text = match token {
            "YYYY" => format!("{:04}", parts.year),
            "YY" => format!("{:02}", parts.year.rem_euclid(100)),
            "MMMM" => locale.months[month].clone(),
            "MMM" => locale.months_short[month].clone(),
            "MM" => format!("{:02}", parts.month),
            "M" => parts.month.to_string(),
            "DDDD" => format!("{year_day:03}"),
            "DDD" => year_day.to_string(),
            "DD" => format!("{:02}", parts.day),
            "D" => parts.day.to_string(),
            "dddd" => locale.weekdays[weekday].clone(),
            "ddd" => locale.weekdays_short[weekday].clone(),
            "dd" => locale.weekdays_min[weekday].clone(),
            "d" => weekday.to_string(),
            "HH" => format!("{:02}", parts.hour),
            "H" => parts.hour.to_string(),
            "hh" => format!("{hour12:02}"),
            "h" => hour12.to_string(),
            "mm" => format!("{:02}", parts.minute),
            "m" => parts.minute.to_string(),
            "ss" => format!("{:02}", parts.second),
            "s" => parts.second.to_string(),
            "SSS" => format!("{:03}", parts.millisecond),
            "SS" => format!("{:02}", parts.millisecond / 10),
            "S" => (parts.millisecond / 100).to_string(),
            "A" => locale.meridiem(parts.hour, parts.minute).upper_case.clone(),
            "a" => locale.meridiem(parts.hour, parts.minute).lower_case.clone(),
            _ => unreachable!("every token is formatted or expanded"),
        };
        out.extend_from_slice(text.as_bytes());
    }
    if out.len() > MAX_OUTPUT_BYTES {
        return Err(DateTimeFormatError::OutputTooLarge);
    }
    Ok(())
}

fn days_in_month(year: i64, month: u32) -> u32 {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let yoe = year - era * 400;
    let month = i64::from(month);
    let day = i64::from(day);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_year_from_days(days: i64) -> i64 {
    let days = days + 719_468;
    let era = (if days >= 0 { days } else { days - 146_096 }) / 146_097;
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let month = (5 * doy + 2) / 153;
    year + i64::from(month >= 10)
}

fn iso_week(days: i64, weekday: usize) -> (i64, i64) {
    let iso_weekday = if weekday == 0 { 7 } else { weekday } as i64;
    let thursday = days + 4 - iso_weekday;
    let year = civil_year_from_days(thursday);
    let january_fourth = days_from_civil(year, 1, 4);
    let january_fourth_weekday = (january_fourth + 4).rem_euclid(7) as i64;
    let january_fourth_iso = if january_fourth_weekday == 0 {
        7
    } else {
        january_fourth_weekday
    };
    let week_one_monday = january_fourth - (january_fourth_iso - 1);
    (year, (thursday - week_one_monday) / 7 + 1)
}

fn append_token(
    out: &mut Vec<u8>,
    token: u8,
    parts: DateTimeParts,
    weekday: usize,
    year_day: i64,
    unix: i64,
) -> Result<(), DateTimeFormatError> {
    const WEEKDAYS: [&[u8]; 7] = [
        b"Sunday",
        b"Monday",
        b"Tuesday",
        b"Wednesday",
        b"Thursday",
        b"Friday",
        b"Saturday",
    ];
    const WEEKDAY_ABBR: [&[u8]; 7] = [b"Sun", b"Mon", b"Tue", b"Wed", b"Thu", b"Fri", b"Sat"];
    const MONTHS: [&[u8]; 12] = [
        b"January",
        b"February",
        b"March",
        b"April",
        b"May",
        b"June",
        b"July",
        b"August",
        b"September",
        b"October",
        b"November",
        b"December",
    ];
    const MONTH_ABBR: [&[u8]; 12] = [
        b"Jan", b"Feb", b"Mar", b"Apr", b"May", b"Jun", b"Jul", b"Aug", b"Sep", b"Oct", b"Nov",
        b"Dec",
    ];
    let month = parts.month as usize - 1;
    let hour12 = match parts.hour % 12 {
        0 => 12,
        value => value,
    };
    let period = if parts.hour < 12 {
        b"AM".as_slice()
    } else {
        b"PM".as_slice()
    };
    let text = match token {
        b'a' => WEEKDAY_ABBR[weekday].to_vec(),
        b'A' => WEEKDAYS[weekday].to_vec(),
        b'b' | b'h' => MONTH_ABBR[month].to_vec(),
        b'B' => MONTHS[month].to_vec(),
        b'C' => format!("{:02}", parts.year / 100).into_bytes(),
        b'd' => format!("{:02}", parts.day).into_bytes(),
        b'D' => format!(
            "{:02}/{:02}/{:02}",
            parts.month,
            parts.day,
            parts.year % 100
        )
        .into_bytes(),
        b'e' => format!("{:2}", parts.day).into_bytes(),
        b'F' => format!("{:04}-{:02}-{:02}", parts.year, parts.month, parts.day).into_bytes(),
        b'g' => {
            let (year, _) = iso_week(days_from_civil(parts.year, parts.month, parts.day), weekday);
            format!("{:02}", year % 100).into_bytes()
        }
        b'G' => {
            let (year, _) = iso_week(days_from_civil(parts.year, parts.month, parts.day), weekday);
            format!("{:04}", year).into_bytes()
        }
        b'V' => {
            let (_, week) = iso_week(days_from_civil(parts.year, parts.month, parts.day), weekday);
            format!("{:02}", week).into_bytes()
        }
        b'H' => format!("{:02}", parts.hour).into_bytes(),
        b'I' => format!("{:02}", hour12).into_bytes(),
        b'j' => format!("{:03}", year_day + 1).into_bytes(),
        b'L' => format!("{:03}", parts.millisecond).into_bytes(),
        b'm' => format!("{:02}", parts.month).into_bytes(),
        b'M' => format!("{:02}", parts.minute).into_bytes(),
        b'n' => b"\n".to_vec(),
        b'p' => period.to_vec(),
        b'P' => period.iter().map(u8::to_ascii_lowercase).collect(),
        b'r' => format!(
            "{:02}:{:02}:{:02} {}",
            hour12,
            parts.minute,
            parts.second,
            String::from_utf8_lossy(period)
        )
        .into_bytes(),
        b'R' => format!("{:02}:{:02}", parts.hour, parts.minute).into_bytes(),
        b's' => unix.to_string().into_bytes(),
        b'S' => format!("{:02}", parts.second).into_bytes(),
        b't' => b"\t".to_vec(),
        b'T' | b'X' => {
            format!("{:02}:{:02}:{:02}", parts.hour, parts.minute, parts.second).into_bytes()
        }
        b'u' => (if weekday == 0 { 7 } else { weekday })
            .to_string()
            .into_bytes(),
        b'U' => format!("{:02}", (year_day + 7 - weekday as i64) / 7).into_bytes(),
        b'w' => weekday.to_string().into_bytes(),
        b'W' => format!("{:02}", (year_day + 7 - (weekday + 6) as i64 % 7) / 7).into_bytes(),
        b'x' => format!(
            "{:02}/{:02}/{:02}",
            parts.month,
            parts.day,
            parts.year % 100
        )
        .into_bytes(),
        b'y' => format!("{:02}", parts.year % 100).into_bytes(),
        b'Y' => format!("{:04}", parts.year).into_bytes(),
        b'z' => {
            let offset = parts.offset_seconds;
            let sign = if offset < 0 { '-' } else { '+' };
            let magnitude = offset.unsigned_abs();
            format!("{sign}{:02}{:02}", magnitude / 3600, magnitude % 3600 / 60).into_bytes()
        }
        b'Z' if parts.offset_seconds == 0 => b"UTC".to_vec(),
        b'%' => b"%".to_vec(),
        b'c' => {
            let mut value = Vec::new();
            append_token(&mut value, b'a', parts, weekday, year_day, unix)?;
            value.push(b' ');
            append_token(&mut value, b'b', parts, weekday, year_day, unix)?;
            value.push(b' ');
            append_token(&mut value, b'e', parts, weekday, year_day, unix)?;
            value.push(b' ');
            append_token(&mut value, b'T', parts, weekday, year_day, unix)?;
            value.push(b' ');
            append_token(&mut value, b'Y', parts, weekday, year_day, unix)?;
            value
        }
        _ => return Err(DateTimeFormatError::InvalidFormat),
    };
    out.extend_from_slice(&text);
    Ok(())
}

#[no_mangle]
pub unsafe extern "C" fn rove_datetime_format(
    parts: *const DateTimeParts,
    format: *const u8,
    format_len: usize,
    locale: *const u8,
    locale_len: usize,
    out: *mut u8,
    out_capacity: usize,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if parts.is_null()
            || (format_len > 0 && format.is_null())
            || (locale_len > 0 && locale.is_null())
            || (out_capacity > 0 && out.is_null())
        {
            return INVALID_ARGUMENT;
        }
        let format = if format_len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(format, format_len) }
        };
        let locale = if locale_len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(locale, locale_len) }
        };
        let result = match format_datetime(unsafe { *parts }, format, locale) {
            Ok(value) => value,
            Err(DateTimeFormatError::InvalidFormat) => return INVALID_FORMAT,
            Err(DateTimeFormatError::UnsupportedLocale) => return UNSUPPORTED_LOCALE,
            Err(DateTimeFormatError::OutputTooLarge) => return OUTPUT_TOO_LARGE,
            Err(DateTimeFormatError::InvalidDateTime) => return INVALID_DATETIME,
        };
        if !out.is_null() && out_capacity >= result.len() {
            unsafe { std::ptr::copy_nonoverlapping(result.as_ptr(), out, result.len()) };
        }
        result.len() as i32
    }))
    .unwrap_or(INVALID_ARGUMENT)
}

#[cfg(not(feature = "rust-host"))]
#[repr(C)]
struct DateTimeApi {
    version: u32,
    format: unsafe extern "C" fn(
        *const DateTimeParts,
        *const u8,
        usize,
        *const u8,
        usize,
        *mut u8,
        usize,
    ) -> i32,
}
#[cfg(not(feature = "rust-host"))]
static API: DateTimeApi = DateTimeApi {
    version: 1,
    format: rove_datetime_format,
};
#[cfg(not(feature = "rust-host"))]
unsafe extern "C" {
    fn local_luau_set_rust_datetime_api(api: *const DateTimeApi) -> i32;
}
#[cfg(not(feature = "rust-host"))]
pub fn install() {
    static INIT: Once = Once::new();
    INIT.call_once(|| assert_eq!(unsafe { local_luau_set_rust_datetime_api(&API) }, 1));
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parts() -> DateTimeParts {
        DateTimeParts {
            year: 2020,
            month: 1,
            day: 2,
            hour: 15,
            minute: 4,
            second: 5,
            millisecond: 6,
            offset_seconds: 0,
        }
    }
    #[test]
    fn formats_numeric_named_and_composite_fields() {
        assert_eq!(
            format_datetime(parts(), b"%Y-%m-%d %H:%M:%S.%L", b"en").unwrap(),
            b"2020-01-02 15:04:05.006"
        );
        assert_eq!(
            format_datetime(parts(), b"%A %a %B %b %e %j %I %p %r", b"en-US").unwrap(),
            b"Thursday Thu January Jan  2 002 03 PM 03:04:05 PM"
        );
        assert_eq!(
            format_datetime(parts(), b"%D %F %T %x %X %c %%", b"en").unwrap(),
            b"01/02/20 2020-01-02 15:04:05 01/02/20 15:04:05 Thu Jan  2 15:04:05 2020 %"
        );
    }
    #[test]
    fn iso_weeks_use_thursday_based_week_years() {
        let boundary = days_from_civil(2020, 12, 31);
        assert_eq!(civil_year_from_days(boundary), 2020);
        assert_eq!(iso_week(boundary, 4), (2020, 53));
        for (year, month, day, expected) in [
            (2021, 1, 1, "2020 20 53"),
            (2019, 12, 30, "2020 20 01"),
            (2018, 12, 31, "2019 19 01"),
            (2020, 12, 31, "2020 20 53"),
            (2022, 1, 3, "2022 22 01"),
            (2021, 1, 4, "2021 21 01"),
            (2016, 1, 1, "2015 15 53"),
            (2010, 1, 1, "2009 09 53"),
        ] {
            let date = DateTimeParts {
                year,
                month,
                day,
                ..parts()
            };
            assert_eq!(
                format_datetime(date, b"%G %g %V", b"en").unwrap(),
                expected.as_bytes()
            );
        }
    }

    #[test]
    fn handles_epoch_offsets_weekdays_and_negative_dates() {
        let epoch = DateTimeParts {
            year: 1970,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            millisecond: 0,
            offset_seconds: 0,
        };
        assert_eq!(
            format_datetime(epoch, b"%s %u %w %U %W %z %Z", b"en").unwrap(),
            b"0 4 4 00 00 +0000 UTC"
        );
        let negative = DateTimeParts {
            year: 1969,
            month: 12,
            day: 31,
            hour: 23,
            minute: 59,
            second: 59,
            millisecond: 999,
            offset_seconds: 0,
        };
        assert_eq!(format_datetime(negative, b"%s", b"en").unwrap(), b"-1");
        let local = DateTimeParts {
            offset_seconds: 20_700,
            ..parts()
        };
        assert_eq!(format_datetime(local, b"%z", b"en").unwrap(), b"+0545");
    }
    #[test]
    fn formats_with_a_roblox_locale_config() {
        // A made-up config in Roblox's DateTimeLocaleConfigs shape; the
        // meridiem markers apply from their hhmm onward (checked on Roblox
        // with zh-cn, whose 中午 runs from 11:30 to 12:29).
        let dir = std::env::temp_dir().join(format!("rove-dt-locale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let names = |prefix: &str, count: usize| {
            serde_json::to_string(&(1..=count).map(|i| format!("{prefix}{i}")).collect::<Vec<_>>()).unwrap()
        };
        let config = format!(
            r#"{{"months":{},"monthsShort":{},"weekdays":{},"weekdaysShort":{},"weekdaysMin":{},
            "longDateFormat":{{"LT":"HH.mm","LTS":"HH.mm.ss","L":"DD.MM.YYYY","LL":"D [de] MMMM","LLL":"LL","LLLL":"dddd A","l":"D","ll":"MMM","lll":"ddd","llll":"dd a"}},
            "meridiem":[{{"startFrom":0,"lowerCase":"n","upperCase":"N"}},{{"startFrom":1130,"lowerCase":"m","upperCase":"M"}},{{"startFrom":1230,"lowerCase":"p","upperCase":"P"}}],
            "week":{{"dow":1,"doy":4}}}}"#,
            names("mon", 12),
            names("mo", 12),
            names("day", 7),
            names("da", 7),
            names("d", 7)
        );
        std::fs::write(dir.join("xx-yy.json"), config).unwrap();
        std::fs::write(dir.join("broken.json"), "{").unwrap();
        let content = ContentLocales::open(dir.clone()).unwrap();
        assert!(content.config("broken").is_none());
        assert!(content.config("zz-zz").is_none());
        let locale = content.config("xx-yy").unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let format = |hour, minute, text: &str| {
            let mut out = Vec::new();
            let parts = DateTimeParts { hour, minute, ..parts() };
            append_roblox_format(&mut out, text.as_bytes(), parts, &locale, 0).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            format(15, 4, "MMMM MMM dddd ddd dd LT LTS L LL LLL"),
            "mon1 mo1 day5 da5 d5 15.04 15.04.05 02.01.2020 2 de mon1 "
        );
        assert_eq!(format(11, 29, "A a"), "N n");
        assert_eq!(format(11, 30, "A LLLL"), "M day5 M");
        assert_eq!(format(12, 29, "llll"), "d5 m");
        assert_eq!(format(12, 30, "A a"), "P p");
    }

    #[test]
    fn rejects_invalid_inputs_and_bounds_output() {
        assert_eq!(
            format_datetime(parts(), b"%Q", b"en"),
            Err(DateTimeFormatError::InvalidFormat)
        );
        assert_eq!(
            format_datetime(parts(), b"%", b"en"),
            Err(DateTimeFormatError::InvalidFormat)
        );
        assert_eq!(
            format_datetime(parts(), b"%Y", b"zz"),
            Err(DateTimeFormatError::UnsupportedLocale)
        );
        assert_eq!(format_datetime(parts(), b"%Y", b"en"), Ok(b"2020".to_vec()));
        assert_eq!(
            format_datetime(parts(), &vec![b'x'; MAX_OUTPUT_BYTES + 1], b"en"),
            Err(DateTimeFormatError::InvalidFormat)
        );
        let long = format!("{:4096}", "x");
        assert!(format_datetime(parts(), long.as_bytes(), b"en").is_ok());
    }

    #[test]
    fn missing_locale_names_follow_roblox_normalisation() {
        // Roblox (checked): lowercased, '_' read as '-', other bytes kept.
        assert_eq!(missing_locale_name(b"en-US"), None);
        assert_eq!(missing_locale_name(b"de_DE"), None);
        assert_eq!(missing_locale_name(b"QQ_qq").as_deref(), Some(&b"qq-qq"[..]));
        assert_eq!(missing_locale_name(b"de").as_deref(), Some(&b"de"[..]));
        assert_eq!(missing_locale_name(b"").as_deref(), Some(&b""[..]));
        assert_eq!(missing_locale_name(b"A b/../x").as_deref(), Some(&b"a b/../x"[..]));
    }
}
