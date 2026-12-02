//! DateTime and Random host values, with the old compatibility algorithms kept local.
use mlua::{
    AnyUserData, Lua, MetaMethod, Result, UserData, UserDataFields, UserDataMethods, Value, Vector,
};
use serde_json::{json, Value as Json};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
#[path = "temporal_tests.rs"]
mod tests;

const MIN_MS: i64 = -17_987_443_200_000;
const MAX_MS: i64 = 253_402_300_799_999;
const US: i64 = 1_000_000;
const MIN_US: i64 = MIN_MS * 1000;
const MAX_US: i64 = MAX_MS * 1000 + 999;
/// Last whole second Roblox converts with localtime() (3000-12-31T23:59:59Z).
const LOCALTIME_MAX_SECS: i64 = 32_535_215_999;
const MULTIPLIER: u64 = 6_364_136_223_846_793_005;
const INCREMENT: u64 = 105;
const MAX_SEED: f64 = 9_007_199_254_740_991.0;

/// Roblox keeps a DateTime as two boost ptimes with microsecond ticks: the
/// UTC time and the local wall time, each computed when the value is made
/// (decompiled player, checked on a server). Equality, the timestamps and
/// the universal fields read `utc`; ToLocalTime/FormatLocalTime read `local`.
#[derive(Clone, Copy)]
struct DateTimeValue {
    utc: i64,
    local: i64,
}
#[derive(Clone, Copy)]
struct RandomValue {
    state: u64,
}

fn error(s: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(s.into())
}
fn floor_div(a: i64, b: i64) -> i64 {
    a.div_euclid(b)
}
fn days_from_civil(mut y: i64, m: u32, d: u32) -> i64 {
    y -= i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 }.div_euclid(400);
    let yoe = (y - era * 400) as u32;
    let mp = m as i32 + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp as u32 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 }.div_euclid(146097);
    let doe = (z - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = (mp as i32 + if mp < 10 { 3 } else { -9 }) as u32;
    y += i64::from(m <= 2);
    (y, m, d)
}
fn leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}
fn days_month(y: i64, m: u32) -> u32 {
    [
        31,
        if leap(y) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ][(m - 1) as usize]
}
impl DateTimeValue {
    /// UTC microseconds; the local time comes from `local_of`.
    fn universal(utc: i64) -> Self {
        DateTimeValue { utc, local: local_of(utc) }
    }
    /// DateTime.fromUnixTimestamp: whole seconds.
    fn from_secs(secs: i64) -> Self {
        Self::universal(secs * US)
    }
    /// DateTime.fromUnixTimestampMillis: the seconds truncated toward zero
    /// are converted, then the signed millisecond remainder is added to both
    /// times (so -500 ms reads 23:59:59.500 local, unlike an ISO time).
    fn from_millis(ms: i64) -> Self {
        let base = Self::from_secs(ms / 1000);
        let rem = ms % 1000 * 1000;
        DateTimeValue { utc: base.utc + rem, local: base.local + rem }
    }
    /// DateTime.fromLocalTime: the wall time is kept as given.
    fn from_local(wall: i64) -> Self {
        DateTimeValue { utc: utc_of_local(wall), local: wall }
    }
    /// UnixTimestampMillis (and tostring): truncated toward zero.
    fn millis(&self) -> i64 {
        self.utc / 1000
    }
}
fn checked_millis(n: i64) -> Result<DateTimeValue> {
    if !(MIN_MS..=MAX_MS).contains(&n) {
        Err(error(
            "DateTime timestamp is outside the supported 1400-9999 range",
        ))
    } else {
        Ok(DateTimeValue::from_millis(n))
    }
}
/// Roblox's UTC to local conversion: when the whole seconds (truncated
/// toward zero) are in [0, 3000-12-31T23:59:59], localtime() of those
/// seconds plus the UTC time's floored sub-second fraction; otherwise the
/// current UTC offset is added. So a time in (-1 s, 0) reads back as
/// 1970-01-01T00:00:00.xxx local even in UTC (checked on a server).
fn local_of(utc: i64) -> i64 {
    let secs = utc / US;
    if !(0..=LOCALTIME_MAX_SECS).contains(&secs) {
        return utc + local_offset_ms() * 1000;
    }
    (secs + offset_at(secs)) * US + utc.rem_euclid(US)
}
/// The host's UTC offset in seconds at `secs` (localtime()).
fn offset_at(secs: i64) -> i64 {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "freebsd"))]
    {
        let t = secs as libc::time_t;
        let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
        if unsafe { libc::localtime_r(&t, tm.as_mut_ptr()) }.is_null() {
            return 0;
        }
        return unsafe { tm.assume_init() }.tm_gmtoff;
    }
    #[allow(unreachable_code)]
    {
        let _ = secs;
        local_offset_ms() / 1000
    }
}
/// Roblox's local to UTC conversion: mktime() of the wall time's fields
/// with tm_isdst 0; when that is at least 1, mktime() again with the
/// tm_isdst it found, plus the wall time's sub-second fraction. Otherwise
/// (before 1970-01-01T00:00:01 local, or an error) the current offset.
fn utc_of_local(wall: i64) -> i64 {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "freebsd"))]
    {
        let secs = wall.div_euclid(US);
        let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
        let tod = secs.rem_euclid(86_400);
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = (y - 1900) as libc::c_int;
        tm.tm_mon = m as libc::c_int - 1;
        tm.tm_mday = d as libc::c_int;
        tm.tm_hour = (tod / 3600) as libc::c_int;
        tm.tm_min = (tod / 60 % 60) as libc::c_int;
        tm.tm_sec = (tod % 60) as libc::c_int;
        let mut probe = tm;
        if unsafe { libc::mktime(&mut probe) } >= 1 {
            tm.tm_isdst = probe.tm_isdst;
            let t = unsafe { libc::mktime(&mut tm) } as i64;
            return t * US + wall.rem_euclid(US);
        }
    }
    wall - local_offset_ms() * 1000
}
fn finite(v: f64) -> Result<f64> {
    if v.is_finite() {
        Ok(v)
    } else {
        Err(error("number must be finite"))
    }
}
/// Roblox (checked): an omitted component takes its default, an explicit
/// nil or non-number is a luaL_checknumber error, numeric strings convert,
/// extra arguments are ignored and bad fields share one message.
fn components_unclamped(lua: &Lua, args: Vec<Value>, function: &str) -> Result<i64> {
    let fields = || error(FIELDS_OUT_OF_RANGE);
    let mut v = [1970i64, 1, 1, 0, 0, 0, 0];
    for (i, slot) in v.iter_mut().enumerate() {
        if i >= args.len() {
            break;
        }
        let n = super::ctor_args::check_number(lua, &args, i, function)?;
        // cvttsd2si: truncate; NaN and values outside i32 become i32::MIN.
        let n = if n > -2_147_483_649.0 && n < 2_147_483_648.0 { n as i32 } else { i32::MIN };
        // Milliseconds are kept in 31 bits (2^31-1 reads back as -1).
        let n = if i == 6 { n.wrapping_shl(1) >> 1 } else { n };
        *slot = i64::from(n);
    }
    let (y, m, d) = (v[0], v[1], v[2]);
    if y > 9999 {
        return Err(error(OVER_MAX));
    }
    if y < 1400 || !(1..=12).contains(&m) || d < 1 || d as u32 > days_month(y, m as u32) {
        return Err(fields());
    }
    let neg = v[3..].iter().any(|x| *x < 0);
    let mut t = [0i64; 4];
    for (dst, &src) in t.iter_mut().zip(&v[3..]) {
        *dst = src.abs();
    }
    let millis = t[0]
        .checked_mul(60)
        .and_then(|v| v.checked_add(t[1]))
        .and_then(|v| v.checked_mul(60))
        .and_then(|v| v.checked_add(t[2]))
        .and_then(|v| v.checked_mul(1000))
        .and_then(|v| v.checked_add(t[3]))
        .ok_or_else(|| error(FIELDS_OUT_OF_RANGE))?;
    let signed_millis = if neg { -millis } else { millis };
    days_from_civil(y, m as u32, d as u32)
        .checked_mul(86_400_000)
        .and_then(|day_ms| day_ms.checked_add(signed_millis))
        .ok_or_else(|| error(FIELDS_OUT_OF_RANGE))
}
const FIELDS_OUT_OF_RANGE: &str = "Error interpreting year, month, day, hour, minute, second as a precise point in time. Fields out of range.";
const OVER_MAX: &str = "Over the max DateTime supported: 9999-12-31T23:59:59Z";
const BELOW_MIN: &str = "Below the min DateTime supported: 1400-01-01T00:00:00Z";
fn components(lua: &Lua, args: Vec<Value>, function: &str) -> Result<i64> {
    let result = components_unclamped(lua, args, function)?;
    if result > MAX_MS {
        return Err(error(OVER_MAX));
    }
    if result < MIN_MS {
        return Err(error(BELOW_MIN));
    }
    Ok(result)
}
fn local_offset_ms() -> i64 {
    // The system's current UTC offset: Roblox uses it for DateTime.now()'s
    // local clock and for times outside localtime()'s range (local_of).
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "freebsd"))]
    {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as libc::time_t)
            .unwrap_or(0);
        let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
        let ptr = unsafe { libc::localtime_r(&now, tm.as_mut_ptr()) };
        if ptr.is_null() {
            return 0;
        }
        let local = unsafe { tm.assume_init() };
        return local.tm_gmtoff * 1000;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
        let mut info = TIME_ZONE_INFORMATION::default();
        let state = unsafe { GetTimeZoneInformation(&mut info) };
        let seasonal = match state {
            0 => 0, // no seasonal transition configured
            1 => info.StandardBias,
            2 => info.DaylightBias,
            _ => return 0,
        };
        // Windows bias is the amount added to local time to obtain UTC.
        -(i64::from(info.Bias) + i64::from(seasonal)) * 60_000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        windows
    )))]
    {
        0
    }
}
/// Calendar fields of a microsecond time, floored; Millisecond drops the
/// sub-millisecond part. Out of range is Roblox's range error.
fn us_parts(us: i64) -> Result<(i64, u32, u32, u32, u32, u32, u32)> {
    if us > MAX_US {
        return Err(error(OVER_MAX));
    }
    if us < MIN_US {
        return Err(error(BELOW_MIN));
    }
    let days = floor_div(us, 86_400 * US);
    let rem = us - days * 86_400 * US;
    let (y, m, d) = civil_from_days(days);
    let secs = rem / US;
    let ms = (rem % US / 1000) as u32;
    Ok((y, m, d, (secs / 3600) as u32, (secs / 60 % 60) as u32, (secs % 60) as u32, ms))
}
impl UserData for DateTimeValue {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "DateTime");
        // Both truncate toward zero (Roblox: -999 ms has UnixTimestamp 0).
        f.add_field_method_get("UnixTimestampMillis", |_, v| Ok(v.millis() as f64));
        f.add_field_method_get("UnixTimestamp", |_, v| Ok((v.utc / US) as f64));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| Ok(v.millis().to_string()));
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>()
                .map(|b| a.utc == b.utc)
                .unwrap_or(false))
        });
        m.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (k, _): (Value, Value)| -> Result<()> {
                Err(error(format!("DateTime is immutable ({k:?})")))
            },
        );
        // The conversions take self as a reflection cast: "Argument 1
        // missing or nil", "Unable to cast double to DateTime".
        m.add_function("ToUniversalTime", |lua, args: mlua::MultiValue| {
            let v = datetime_self(lua, &args)?;
            time_table(lua, us_parts(v.utc)?)
        });
        m.add_function("ToLocalTime", |lua, args: mlua::MultiValue| {
            let v = datetime_self(lua, &args)?;
            time_table(lua, us_parts(v.local)?)
        });
        m.add_function("ToIsoDate", |lua, args: mlua::MultiValue| {
            let v = datetime_self(lua, &args)?;
            let (y, mo, d, h, mi, s, _) = us_parts(v.utc)?;
            Ok(format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z"))
        });
        // FormatUniversalTime(format, locale): both strings are required
        // (Luau-style errors); an unknown locale formats as en-us.
        for (method, local) in [("FormatUniversalTime", false), ("FormatLocalTime", true)] {
            m.add_function(method, move |lua, args: mlua::MultiValue| {
                use super::arg_cast::{check_string, check_userdata};
                let v = check_userdata::<DateTimeValue>(lua, &args, 0, method, "DateTime")?;
                let fmt = check_string(lua, &args, 1, method)?;
                let locale = check_string(lua, &args, 2, method)?;
                let us = if local { v.local } else { v.utc };
                let (y, mo, d, h, mi, s, ms) = us_parts(us)?;
                let parts = crate::engine_datetime::DateTimeParts {
                    year: y,
                    month: mo,
                    day: d,
                    hour: h,
                    minute: mi,
                    second: s,
                    millisecond: ms,
                    offset_seconds: ((us - v.utc).div_euclid(US)) as i32,
                };
                // The engine reads both as C strings.
                let c_str = |s: &[u8]| s[..s.iter().position(|&b| b == 0).unwrap_or(s.len())].to_vec();
                let locale = c_str(&locale.as_bytes());
                log_missing_locale(lua, &locale)?;
                let out = crate::engine_datetime::format_roblox(
                    parts,
                    &c_str(&fmt.as_bytes()),
                    &locale,
                )
                .map_err(|e| error(format!("DateTime format error: {e:?}")))?;
                lua.create_string(out)
            });
        }
    }
}
/// Locale names already reported in this VM.
#[derive(Default)]
struct LoggedLocales(std::cell::RefCell<std::collections::HashSet<Vec<u8>>>);

/// Names remembered per VM; past this a missing name is reported every time.
const MAX_LOGGED_LOCALES: usize = 1024;

/// Roblox logs a `MessageError` the first time a locale without a config is
/// used (once per normalised name; "qq-qq" and "QQ_qq" log once), then
/// formats with en-us: "Error in loading DateTimeLocaleConfig file of qq-qq
/// (Unable to load rbxasset://configs/DateTimeLocaleConfigs/qq-qq.json)".
fn log_missing_locale(lua: &Lua, locale: &[u8]) -> Result<()> {
    let Some(name) = crate::engine_datetime::missing_locale_name(locale) else {
        return Ok(());
    };
    let Some(world) = lua.app_data_ref::<super::world::WorldRef>().map(|world| world.clone()) else {
        return Ok(());
    };
    if lua.app_data_ref::<LoggedLocales>().is_none() {
        lua.set_app_data(LoggedLocales::default());
    }
    let first = lua.app_data_ref::<LoggedLocales>().is_some_and(|logged| {
        let mut logged = logged.0.borrow_mut();
        if logged.contains(&name) {
            false
        } else {
            if logged.len() < MAX_LOGGED_LOCALES {
                logged.insert(name.clone());
            }
            true
        }
    });
    if !first {
        return Ok(());
    }
    let mut text = b"Error in loading DateTimeLocaleConfig file of ".to_vec();
    text.extend_from_slice(&name);
    text.extend_from_slice(b" (Unable to load rbxasset://configs/DateTimeLocaleConfigs/");
    text.extend_from_slice(&name);
    text.extend_from_slice(b".json)");
    super::source_helpers::engine_log(lua, &world, &text, "MessageError")
}

/// Self of a DateTime conversion method, cast the way Roblox's reflection
/// casts it: a string is read as an integer count of milliseconds
/// (DateTime.ToIsoDate("1000") is "1970-01-01T00:00:01Z", "x" is the epoch).
fn datetime_self(lua: &Lua, args: &mlua::MultiValue) -> Result<DateTimeValue> {
    match args.front() {
        Some(Value::String(s)) => {
            let millis = c_strtoll(&s.as_bytes());
            if !(MIN_MS..=MAX_MS).contains(&millis) {
                return Err(error(format!(
                    "Error interpreting timestampMillis as a precise point in time. Fields out of range. UnixTimestampMillis should be between {MIN_MS} and {MAX_MS}."
                )));
            }
            Ok(DateTimeValue::from_millis(millis))
        }
        _ => super::arg_cast::reflect_userdata::<DateTimeValue>(lua, args, 0, "DateTime"),
    }
}
/// C `strtoll` base 10: leading whitespace, a sign and digits; 0 when no
/// digits start the string, saturating on overflow.
fn c_strtoll(bytes: &[u8]) -> i64 {
    let mut i = 0;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let negative = i < bytes.len() && bytes[i] == b'-';
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let mut value: i64 = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        let digit = (bytes[i] - b'0') as i64;
        value = if negative {
            value.saturating_mul(10).saturating_sub(digit)
        } else {
            value.saturating_mul(10).saturating_add(digit)
        };
        i += 1;
    }
    value
}
fn time_table(
    lua: &Lua,
    (y, m, d, h, mi, s, ms): (i64, u32, u32, u32, u32, u32, u32),
) -> Result<mlua::Table> {
    let t = lua.create_table()?;
    t.set("Year", y)?;
    t.set("Month", m)?;
    t.set("Day", d)?;
    t.set("Hour", h)?;
    t.set("Minute", mi)?;
    t.set("Second", s)?;
    t.set("Millisecond", ms)?;
    Ok(t)
}

fn date_constructor(lua: &Lua, method: &str, args: mlua::Variadic<Value>) -> Result<Value> {
    let nums = args
        .into_iter()
        .map(|v| match v {
            Value::Integer(i) => Ok(Value::Number(i as f64)),
            x => Ok(x),
        })
        .collect::<Result<Vec<_>>>()?;
    let value = match method {
        // Roblox (decompiled): both clocks are cut to whole milliseconds.
        "now" => {
            let utc = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| error("system clock precedes Unix epoch"))?
                .as_millis() as i64
                * 1000;
            DateTimeValue { utc, local: utc + local_offset_ms() * 1000 }
        }
        // Roblox (checked): no argument means 0, an explicit nil or
        // non-number is a luaL_checknumber error, numeric strings convert,
        // the value is truncated and extra arguments are ignored.
        "fromUnixTimestamp" => {
            let n = if nums.is_empty() { 0.0 } else { super::ctor_args::check_number(lua, &nums, 0, method)?.trunc() };
            if !(n >= (MIN_MS / 1000) as f64 && n <= (MAX_MS / 1000) as f64) {
                return Err(error(
                    "Error interpreting timestamp as a precise point in time. Fields out of range. UnixTimestamp should be between -17987443200 and 253402300799.",
                ));
            };
            DateTimeValue::from_secs(n as i64)
        }
        "fromUnixTimestampMillis" => {
            let n = if nums.is_empty() { 0.0 } else { super::ctor_args::check_number(lua, &nums, 0, method)?.trunc() };
            if !(n >= MIN_MS as f64 && n <= MAX_MS as f64) {
                return Err(error(
                    "Error interpreting timestampMillis as a precise point in time. Fields out of range. UnixTimestampMillis should be between -17987443200000 and 253402300799999.",
                ));
            };
            DateTimeValue::from_millis(n as i64)
        }
        "fromUniversalTime" => DateTimeValue::universal(components(lua, nums, method)? * 1000),
        "fromLocalTime" => DateTimeValue::from_local(components(lua, nums, method)? * 1000),
        // Roblox (checked): no argument gives nil; otherwise luaL_checkstring.
        "fromIsoDate" => {
            if nums.is_empty() {
                return Ok(Value::Nil);
            }
            let s = super::ctor_args::check_string(lua, &nums, 0, method)?;
            match parse_iso(&s.as_bytes()) {
                Some(us) => DateTimeValue::universal(us),
                None => return Ok(Value::Nil),
            }
        }
        _ => return Err(error("unknown DateTime constructor")),
    };
    Ok(Value::UserData(lua.create_userdata(value)?))
}
/// DateTime.fromIsoDate, as Roblox does it (checked on a server, and against
/// the decompiled player): the string up to its first NUL is streamed through
/// a boost::date_time `time_input_facet` with the format
/// "%Y-%m-%d %H:%M:%S%F %ZP" into a `local_date_time`; any parse failure or
/// exception is nil. The result is UTC microseconds.
/// - Each literal in the format skips one input character, whatever it is.
/// - %Y reads exactly 4 digits, %m 1-2 digits, %d and %H/%M/%S exactly 2;
///   date fields skip leading whitespace first. Hours, minutes and seconds are
///   added as a duration, so "T25:00:00" and ":99" roll forward.
/// - %F reads '.' and every following digit (first 6 kept); when there is no
///   '.', nothing is consumed and the following literal does not skip.
/// - A failed field falls back to boost's special values ("minimum-date-time"
///   and "maximum-date-time" are the range ends; the others are nil).
/// - %ZP is the rest up to whitespace, read as a POSIX TZ string with boost's
///   posix_time_zone ("+01", "Z", "EST-5EDT,M3.2.0,M11.1.0", ...).
fn parse_iso(input: &[u8]) -> Option<i64> {
    let b = &input[..input.iter().position(|&c| c == 0).unwrap_or(input.len())];
    let n = b.len();
    let space = |c: u8| matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r');
    let mut p = 0;
    while p < n && space(b[p]) {
        p += 1;
    }
    if p == n {
        return None;
    }
    let finish = |us: i64| (MIN_US..=MAX_US).contains(&us).then_some(us);
    let special = |p: usize| {
        let names: [(&[u8], Option<i64>); 5] = [
            (b"not-a-date-time", None),
            (b"-infinity", None),
            (b"+infinity", None),
            (b"minimum-date-time", Some(MIN_US)),
            (b"maximum-date-time", Some(MAX_US)),
        ];
        names
            .iter()
            .find(|(name, _)| b.len() - p >= name.len() && b[p..p + name.len()].eq_ignore_ascii_case(name))
            .and_then(|&(_, us)| us)
            .and_then(finish)
    };
    // Up to `len` digits; `exact` fails (-1) unless all `len` were present.
    let digits = |p: &mut usize, len: usize, exact: bool| -> i64 {
        let start = *p;
        while *p < n && *p - start < len && b[*p].is_ascii_digit() {
            *p += 1;
        }
        let got = *p - start;
        if got == 0 || (exact && got < len) {
            return -1;
        }
        b[start..*p].iter().fold(0, |v, &c| v * 10 + i64::from(c - b'0'))
    };
    let (mut y, mut mo, mut d) = (1400, 1, 1);
    let (mut h, mut mi, mut sec, mut frac) = (0, 0, 0, 0);
    let mut tz: &[u8] = &[];
    let fmt = b"%Y-%m-%d %H:%M:%S%F %ZP";
    let (mut fi, mut use_current) = (0, false);
    while fi < fmt.len() && p < n {
        if fmt[fi] != b'%' {
            fi += 1;
            if use_current {
                use_current = false;
            } else {
                p += 1;
            }
            continue;
        }
        fi += 1;
        if matches!(fmt[fi], b'Y' | b'm' | b'd') {
            while p < n && space(b[p]) {
                p += 1;
            }
        }
        match fmt[fi] {
            b'Y' => {
                let start = p;
                y = digits(&mut p, 4, true);
                if !(1400..=9999).contains(&y) {
                    // The consumed digits stay in the special-value match.
                    return if p == start { special(p) } else { None };
                }
            }
            b'm' => {
                mo = digits(&mut p, 2, false);
                if !(1..=12).contains(&mo) {
                    return special(p);
                }
            }
            b'd' => {
                d = digits(&mut p, 2, true);
                if !(1..=31).contains(&d) {
                    return special(p);
                }
            }
            b'H' | b'M' | b'S' => {
                let v = digits(&mut p, 2, true);
                if v < 0 {
                    return special(p);
                }
                *match fmt[fi] {
                    b'H' => &mut h,
                    b'M' => &mut mi,
                    _ => &mut sec,
                } = v;
            }
            b'F' => {
                if b[p] == b'.' {
                    p += 1;
                    let start = p;
                    while p < n && b[p].is_ascii_digit() {
                        p += 1;
                    }
                    let kept = &b[start..p.min(start + 6)];
                    frac = kept.iter().fold(0, |v, &c| v * 10 + i64::from(c - b'0'))
                        * 10i64.pow(6 - kept.len() as u32);
                }
                use_current = true;
            }
            _ => {
                // %ZP
                fi += 1;
                while p < n && space(b[p]) {
                    p += 1;
                }
                let start = p;
                while p < n && !space(b[p]) {
                    p += 1;
                }
                tz = &b[start..p];
            }
        }
        fi += 1;
    }
    if d > i64::from(days_month(y, mo as u32)) {
        return None;
    }
    let local = days_from_civil(y, mo as u32, d as u32) * US_PER_DAY
        + ((h * 60 + mi) * 60 + sec) * 1_000_000
        + frac;
    if tz.is_empty() {
        return finish(local);
    }
    finish(PosixZone::parse(tz)?.to_utc(local)?)
}

const US_PER_DAY: i64 = 86_400_000_000;
const US_PER_HOUR: i64 = 3_600_000_000;

/// boost::local_time::posix_time_zone, as fromIsoDate builds it from the text
/// after the time.
struct PosixZone {
    base: i64,
    dst: Option<PosixDst>,
}
struct PosixDst {
    adjust: i64,
    start: DstRule,
    end: DstRule,
    start_offset: i64,
    end_offset: i64,
}
#[derive(Clone, Copy)]
enum DstRule {
    /// Mm.w.d: weekday `dow` of week `week` (boost's nth_kday_of_month).
    Nth { month: u32, week: u16, dow: u16 },
    /// A fixed month and day (boost's partial_date).
    Partial { month: u32, day: u32 },
}

impl PosixZone {
    fn parse(s: &[u8]) -> Option<PosixZone> {
        let parts: Vec<&[u8]> = s.split(|&c| c == b',').filter(|t| !t.is_empty()).collect();
        let zone = *parts.first()?;
        let alpha = |c: u8| c.is_ascii_alphabetic();
        let mut i = 0;
        while i < zone.len() && alpha(zone[i]) {
            i += 1;
        }
        let mut base = 0;
        if i < zone.len() {
            let start = i;
            while i < zone.len() && !alpha(zone[i]) {
                i += 1;
            }
            base = posix_duration(&zone[start..i])?;
            if !(-12 * US_PER_HOUR..=14 * US_PER_HOUR).contains(&base) {
                return None;
            }
        }
        if i == zone.len() {
            return Some(PosixZone { base, dst: None });
        }
        while i < zone.len() && alpha(zone[i]) {
            i += 1;
        }
        let mut adjust = US_PER_HOUR;
        if i < zone.len() {
            let start = i;
            while i < zone.len() && !alpha(zone[i]) {
                i += 1;
            }
            adjust = posix_duration(&zone[start..i])?;
        }
        if adjust <= -24 * US_PER_HOUR || adjust >= 24 * US_PER_HOUR {
            return None;
        }
        let slash = |t: &[u8]| -> Vec<Vec<u8>> {
            t.split(|&c| c == b'/').filter(|x| !x.is_empty()).map(<[u8]>::to_vec).collect()
        };
        let (begin, finish) = (slash(parts.get(1)?), slash(parts.get(2)?));
        let (s0, e0) = (begin.first()?, finish.first()?);
        let (start, end) = match s0[0] {
            b'M' => {
                let fields = |t: &[u8]| -> Option<DstRule> {
                    // A missing field reuses the last token, like boost's
                    // tokenizer iterator dereferenced past the end.
                    let toks: Vec<&[u8]> =
                        t.split(|&c| c == b'M' || c == b'.').filter(|x| !x.is_empty()).collect();
                    let last = *toks.last()?;
                    let mut v = [0u16; 3];
                    for (k, slot) in v.iter_mut().enumerate() {
                        *slot = lexical_u16(toks.get(k).copied().unwrap_or(last))?;
                    }
                    ((1..=12).contains(&v[0]) && v[2] <= 6)
                        .then_some(DstRule::Nth { month: u32::from(v[0]), week: v[1], dow: v[2] })
                };
                (fields(s0)?, fields(e0)?)
            }
            b'J' => {
                // Jn, counted in 2001; the start loop uses >=, the end loop >.
                let walk = |t: &[u8], inclusive: bool| -> Option<DstRule> {
                    let mut day = i64::from(lexical_i32(t.get(1..)?)?);
                    let mut month = 1;
                    loop {
                        if month > 12 {
                            return None;
                        }
                        let len = i64::from(days_month(2001, month));
                        if day > len || (inclusive && day == len) {
                            day -= len;
                            month += 1;
                        } else {
                            break;
                        }
                    }
                    let day = u32::from(day as u16);
                    (1..=31).contains(&day).then_some(DstRule::Partial { month, day })
                };
                (walk(s0, true)?, walk(e0, false)?)
            }
            _ => {
                // n: zero-based day of a leap year.
                let nth = |t: &[u8]| -> Option<DstRule> {
                    let days = lexical_i32(t)?.wrapping_add(1);
                    let offset = if days > 1 { i64::from(days.min(366) - 1) } else { 0 };
                    let (_, month, day) = civil_from_days(days_from_civil(2000, 1, 1) + offset);
                    Some(DstRule::Partial { month, day })
                };
                (nth(s0)?, nth(e0)?)
            }
        };
        let offset = |t: Option<&Vec<u8>>| -> Option<i64> {
            let v = t.map_or(Some(2 * US_PER_HOUR), |t| posix_duration(t))?;
            (0..24 * US_PER_HOUR).contains(&v).then_some(v)
        };
        let (start_offset, end_offset) = (offset(begin.get(1))?, offset(finish.get(1))?);
        Some(PosixZone {
            base,
            dst: Some(PosixDst { adjust, start, end, start_offset, end_offset }),
        })
    }

    /// local_date_time(date, time, zone, EXCEPTION_ON_ERROR): ambiguous and
    /// nonexistent local times fail.
    fn to_utc(&self, local: i64) -> Option<i64> {
        let Some(dst) = &self.dst else {
            return Some(local - self.base);
        };
        let day = local.div_euclid(US_PER_DAY);
        let tod = local - day * US_PER_DAY;
        let (year, _, _) = civil_from_days(day);
        let start = dst.start.date(year)?;
        let end = dst.end.date(year)?;
        let minutes = |us: i64| us / 60_000_000;
        let (start_min, end_min, len) =
            (minutes(dst.start_offset), minutes(dst.end_offset), minutes(dst.adjust));
        let at = |m: i64| m * 60_000_000;
        // boost dst_calculator::local_is_dst: Some(in dst) or None (invalid
        // or ambiguous).
        let in_dst = if start < end && day > start && day < end {
            Some(true)
        } else if start < end && (day < start || day > end) {
            Some(false)
        } else if start >= end && day < start && day > end {
            Some(false)
        } else if start >= end && (day > start || day < end) {
            Some(true)
        } else if day == start {
            if tod < at(start_min) {
                Some(false)
            } else if tod >= at(start_min + len) {
                Some(true)
            } else {
                None
            }
        } else if day == end {
            if tod < at(i64::from((end_min - len) as i32)) {
                Some(true)
            } else if tod >= at(end_min) {
                Some(false)
            } else {
                None
            }
        } else {
            None
        };
        Some(local - self.base - if in_dst? { dst.adjust } else { 0 })
    }
}

impl DstRule {
    /// The rule's day (days since 1970) in `year`; None where boost throws.
    fn date(self, year: i64) -> Option<i64> {
        match self {
            DstRule::Nth { month, week, dow } => {
                let mut d = days_from_civil(year, month, 1);
                d += (i64::from(dow) - (d + 4).rem_euclid(7)).rem_euclid(7);
                d += 7 * (i64::from(week) - 1).max(0);
                let (y, m, _) = civil_from_days(d);
                // boost's greg_year here allows up to 10000.
                if y > 10000 {
                    return None;
                }
                Some(if m != month { d - 7 } else { d })
            }
            DstRule::Partial { month, day } => {
                (day <= days_month(year, month)).then(|| days_from_civil(year, month, day))
            }
        }
    }
}

/// boost::date_time::str_from_delimited_time_duration: "-" anywhere first
/// negates; fields split on - : , . are hours, minutes, seconds, fraction.
fn posix_duration(s: &[u8]) -> Option<i64> {
    let negative = s.first() == Some(&b'-');
    let (mut hours, mut minutes, mut seconds, mut frac) = (0i64, 0i64, 0i64, 0i64);
    let fields = s.split(|c| b"-:,.".contains(c)).filter(|t| !t.is_empty());
    for (pos, t) in fields.enumerate() {
        match pos {
            0 => hours = i64::from(lexical_i32(t)?),
            1 => minutes = i64::from(lexical_u16(t)?),
            2 => seconds = i64::from(lexical_u16(t)?),
            3 if t.len() >= 6 => frac = lexical_i64(&t[..6])?,
            3 => frac = lexical_i64(t)? * 10i64.pow(6 - t.len() as u32),
            _ => {}
        }
    }
    let total = ((hours * 60 + minutes) * 60 + seconds) * 1_000_000 + frac;
    Some(if negative { -total } else { total })
}

/// boost::lexical_cast to an integer: an optional sign, then only digits.
fn lexical_digits(t: &[u8]) -> Option<(bool, u64)> {
    let (negative, digits) = match t.first()? {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut v = 0u64;
    for &c in digits {
        v = v.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
    }
    Some((negative, v))
}
fn lexical_i32(t: &[u8]) -> Option<i32> {
    let (negative, v) = lexical_digits(t)?;
    let v = if negative { -i64::try_from(v).ok()? } else { i64::try_from(v).ok()? };
    i32::try_from(v).ok()
}
fn lexical_i64(t: &[u8]) -> Option<i64> {
    let (negative, v) = lexical_digits(t)?;
    let v = i64::try_from(v).ok()?;
    Some(if negative { -v } else { v })
}
/// Unsigned casts accept a minus sign and wrap ("-1" is 65535).
fn lexical_u16(t: &[u8]) -> Option<u16> {
    let (negative, v) = lexical_digits(t)?;
    let v = u16::try_from(v).ok()?;
    Some(if negative { v.wrapping_neg() } else { v })
}

impl UserData for RandomValue {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Random");
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |_, _, ()| Ok("Random"));
        // Roblox: two generators compare equal when their states match.
        m.add_meta_method(MetaMethod::Eq, |_, a, b: Value| {
            Ok(match b {
                Value::UserData(ud) => ud.borrow::<RandomValue>().map(|b| a.state == b.state).unwrap_or(false),
                _ => false,
            })
        });
        m.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (k, _): (Value, Value)| -> Result<()> {
                Err(error(format!("Random is immutable ({k:?})")))
            },
        );
        // Self is checked Luau-style ("invalid argument #1 to 'NextNumber'
        // (Random expected, got nil)"); extra arguments are ignored.
        m.add_function("Clone", |lua, args: mlua::MultiValue| {
            let v = random_self(lua, &args, "Clone")?;
            lua.create_userdata(*v)
        });
        m.add_function("NextNumber", |lua, args: mlua::MultiValue| {
            use super::arg_cast::check_number;
            let mut v = random_self(lua, &args, "NextNumber")?;
            if args.len() == 2 {
                return Err(error("Random:NextNumber requires 0 or 2 arguments"));
            }
            let bounds = if args.len() > 2 {
                Some((check_number(lua, &args, 1, "NextNumber")?, check_number(lua, &args, 2, "NextNumber")?))
            } else {
                None
            };
            let fraction = next_fraction(&mut v);
            let Some((mut a, mut b)) = bounds else {
                return Ok(fraction);
            };
            if a > b {
                std::mem::swap(&mut a, &mut b)
            }
            // NaN and infinite bounds give NaN or inf, as on Roblox.
            let x = a * (1.0 - fraction) + b * fraction;
            Ok(if x < a { a } else if x > b { b } else { x })
        });
        m.add_function("NextInteger", |lua, args: mlua::MultiValue| {
            use super::arg_cast::check_number;
            let mut v = random_self(lua, &args, "NextInteger")?;
            let (lo, hi) = (check_number(lua, &args, 1, "NextInteger")?, check_number(lua, &args, 2, "NextInteger")?);
            // Roblox truncates bounds to int64 the x86 way: out of range (or
            // NaN) becomes i64::MIN.
            let conv = |n: f64| -> i64 {
                if n.is_nan() || !(-9.223372036854775808e18..9.223372036854775808e18).contains(&n) {
                    i64::MIN
                } else {
                    n as i64
                }
            };
            let (mut min, mut max) = (conv(lo), conv(hi));
            if min > max {
                std::mem::swap(&mut min, &mut max)
            }
            let width = (max as i128 - min as i128 + 1) as u128;
            if width <= u32::MAX as u128 {
                let width = width as u64;
                if width >= 4_294_967_295 {
                    let _ = next_u32(&mut v);
                }
                let sample = next_u32(&mut v) as u64;
                return Ok((min as i128 + ((width * sample) >> 32) as i128) as f64);
            }
            // Wider ranges: a 64-bit sample (low word first) times the range
            // size rounded to a float, as Roblox does (2^40+1 acts as 2^40).
            let lo = next_u32(&mut v) as u128;
            let hi = next_u32(&mut v) as u128;
            let sample = lo | (hi << 32);
            let scaled = (width as f32) as u128;
            Ok((min as i128 + ((scaled * sample) >> 64) as i128) as f64)
        });
        m.add_function("NextUnitVector", |lua, args: mlua::MultiValue| {
            let mut v = random_self(lua, &args, "NextUnitVector")?;
            let scale = 1.0 / 4_294_967_296.0;
            let af = (next_u32(&mut v) as f64 * scale) as f32;
            let hf = (next_u32(&mut v) as f64 * scale) as f32;
            let angle = af * (2.0 * std::f64::consts::PI) as f32;
            let height = hf * 2.0 - 1.0;
            let radius = (1.0 - height * height).max(0.0).sqrt();
            Ok(Vector::new(
                radius * (angle as f64).cos() as f32,
                radius * (angle as f64).sin() as f32,
                height,
            ))
        });
        m.add_function("Shuffle", |lua, args: mlua::MultiValue| {
            let mut v = random_self(lua, &args, "Shuffle")?;
            let t = match args.get(1) {
                Some(Value::Table(t)) => t.clone(),
                _ => return Err(super::arg_cast::type_error(lua, &args, 1, "Shuffle", "table")),
            };
            // Roblox shuffles the array part (#t), which must hold no nil.
            let len = t.raw_len();
            if len > 1_000_000 {
                return Err(error(
                    "Random:Shuffle array exceeds the local 1,000,000 item limit",
                ));
            }
            for i in 1..=len {
                if t.raw_get::<Value>(i)?.is_nil() {
                    return Err(error(
                        "Attempted to shuffle table containing nil values. This is not allowed because the table length may change.",
                    ));
                }
            }
            if len > 1 && t.is_readonly() {
                return Err(error("attempt to modify a readonly table"));
            }
            for i in (2..=len).rev() {
                let j = 1 + ((i as u64 * next_u32(&mut v) as u64) >> 32) as usize;
                let a: Value = t.raw_get(i)?;
                let b: Value = t.raw_get(j)?;
                t.raw_set(i, b)?;
                t.raw_set(j, a)?;
            }
            Ok(())
        });
    }
}
/// The generator a Random method was called on, borrowed for update.
fn random_self(
    lua: &Lua,
    args: &mlua::MultiValue,
    method: &str,
) -> Result<mlua::UserDataRefMut<RandomValue>> {
    match args.front() {
        Some(Value::UserData(ud)) if ud.borrow::<RandomValue>().is_ok() => ud.borrow_mut::<RandomValue>(),
        _ => Err(super::arg_cast::type_error(lua, args, 0, method, "Random")),
    }
}
fn next_u32(v: &mut RandomValue) -> u32 {
    let old = v.state;
    v.state = old.wrapping_mul(MULTIPLIER).wrapping_add(INCREMENT);
    let shifted = (((old >> 18) ^ old) >> 27) as u32;
    let rot = (old >> 59) as u32;
    (shifted >> rot) | (shifted << ((0u32.wrapping_sub(rot)) & 31))
}
fn next_fraction(v: &mut RandomValue) -> f64 {
    let lo = next_u32(v) as u64;
    let hi = next_u32(v) as u64;
    ((lo | (hi << 32)) as f64) * 2f64.powi(-64)
}
fn seed(n: f64) -> Result<u64> {
    finite(n)?;
    if n < -MAX_SEED || n > MAX_SEED {
        return Err(error(
            "Random seed must be finite and within +/- (2^53 - 1)",
        ));
    }
    Ok((INCREMENT.wrapping_add(n.trunc() as i64 as u64))
        .wrapping_mul(MULTIPLIER)
        .wrapping_add(INCREMENT))
}
fn random_new(lua: &Lua, args: mlua::Variadic<Value>) -> Result<AnyUserData> {
    let state = match args.first() {
        None | Some(Value::Nil) => {
            let mut b = [0u8; 8];
            rove_client_core::entropy::fill(&mut b)
                .map_err(|_| error("Random.new could not read host entropy"))?;
            seed((u64::from_ne_bytes(b) & MAX_SEED as u64) as f64)?
        }
        Some(Value::Integer(i)) => seed(*i as f64)?,
        Some(Value::Number(n)) => seed(*n)?,
        Some(v @ Value::String(_)) => match lua.coerce_number(v.clone())? {
            Some(n) => seed(n)?,
            None => return Err(error("invalid argument #1 to 'new' (number expected, got string)")),
        },
        Some(other) => {
            return Err(error(&format!(
                "invalid argument #1 to 'new' (number expected, got {})",
                super::world::luau_typeof(lua, other)
            )))
        }
    };
    lua.create_userdata(RandomValue { state })
}
/// `{"$datetime": ms}` for whole milliseconds (the old format, and what the
/// wire carries); `{"$datetime_us": us}` when the UTC time has microseconds.
/// Both decode the way the matching constructor builds the local time.
fn codec_encode(u: &AnyUserData) -> Result<Option<Json>> {
    match u.borrow::<DateTimeValue>() {
        Ok(v) if v.utc % 1000 == 0 => Ok(Some(json!({"$datetime": v.utc / 1000}))),
        Ok(v) => Ok(Some(json!({"$datetime_us": v.utc}))),
        Err(_) => Ok(None),
    }
}
fn codec_decode(lua: &Lua, j: &Json) -> Result<Value> {
    let value = if let Some(us) = j.get("$datetime_us") {
        let us = us
            .as_i64()
            .ok_or_else(|| error("$datetime_us must be an integer microsecond timestamp"))?;
        if !(MIN_US..=MAX_US).contains(&us) {
            return Err(error("DateTime timestamp is outside the supported 1400-9999 range"));
        }
        DateTimeValue::universal(us)
    } else {
        let n = j
            .get("$datetime")
            .and_then(Json::as_i64)
            .ok_or_else(|| error("$datetime must be an integer millisecond timestamp"))?;
        checked_millis(n)?
    };
    Ok(Value::UserData(lua.create_userdata(value)?))
}

// The restricted program VM needs Random without the full DateTime/codec surface.
pub(super) fn install_random(lua: &Lua) -> Result<()> {
    let random = lua.create_table()?;
    random.set(
        "new",
        lua.create_function(|lua, args: mlua::Variadic<Value>| random_new(lua, args))?,
    )?;
    random.set_readonly(true);
    lua.globals().set("Random", random)
}

pub fn install(lua: &Lua) -> Result<()> {
    let dt = lua.create_table()?;
    for name in [
        "now",
        "fromUnixTimestamp",
        "fromUnixTimestampMillis",
        "fromUniversalTime",
        "fromLocalTime",
        "fromIsoDate",
    ] {
        let n = name.to_owned();
        dt.set(
            name,
            lua.create_function(move |lua, args: mlua::Variadic<Value>| {
                date_constructor(lua, &n, args)
            })?,
        )?;
    }
    dt.set_readonly(true);
    lua.globals().set("DateTime", dt)?;
    install_random(lua)?;
    for key in ["$datetime", "$datetime_us"] {
        super::values::register_codec(
            lua,
            super::values::Codec {
                key,
                type_name: "DateTime",
                decode: codec_decode,
                encode: codec_encode,
            },
        )?;
    }
    Ok(())
}
