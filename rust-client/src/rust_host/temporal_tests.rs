use super::{install, offset_at};
use crate::rust_host::values;
use mlua::Lua;
use serde_json::json;

fn runtime() -> Lua {
    let lua = Lua::new();
    install(&lua).expect("DateTime and Random install");
    lua
}

#[test]
fn datetime_handles_leap_days_epoch_flooring_and_iso_format() {
    let lua = runtime();
    let (stamp, iso, year, month, day, ms): (f64, String, i64, i64, i64, i64) = lua
        .load(
            r#"
            local d = DateTime.fromUniversalTime(2024, 2, 29, 23, 59, 58, 123)
            local parts = d:ToUniversalTime()
            local preEpoch = DateTime.fromUnixTimestamp(-0.0001)
            return d.UnixTimestampMillis, d:ToIsoDate(), parts.Year, parts.Month,
                parts.Day, DateTime.fromUnixTimestampMillis(-1).UnixTimestampMillis
        "#,
        )
        .eval()
        .expect("UTC DateTime behavior");
    assert_eq!(iso, "2024-02-29T23:59:58Z");
    assert_eq!((year, month, day, ms), (2024, 2, 29, -1));
    assert!(stamp > 1_700_000_000_000.0);
    let epoch: f64 = lua
        .load("return DateTime.fromUnixTimestamp(-0.0001).UnixTimestampMillis")
        .eval()
        .expect("negative subsecond behavior");
    assert_eq!(epoch, 0.0);
    let formatted: String = lua
        .load("return DateTime.fromIsoDate('2020-02-29T03:04:05.006Z'):FormatUniversalTime('YYYY-MM-DD HH:mm:ss.SSS', 'en-us')")
        .eval()
        .expect("DateTime format");
    assert_eq!(formatted, "2020-02-29 03:04:05.006");
    let invalid: bool = lua
        .load("return DateTime.fromIsoDate('2023-02-29') == nil and not pcall(function() DateTime.fromUniversalTime(2023, 2, 29) end)")
        .eval()
        .expect("invalid calendar date");
    assert!(invalid);
}

#[test]
fn datetime_local_constructors_use_the_host_offset_at_that_time() {
    let lua = runtime();
    let (local, utc): (f64, f64) = lua
        .load(r#"
            local d = DateTime.fromLocalTime(2024, 6, 1, 12, 30, 0, 250)
            local p = d:ToLocalTime()
            assert(p.Year == 2024 and p.Month == 6 and p.Day == 1)
            assert(p.Hour == 12 and p.Minute == 30 and p.Millisecond == 250)
            return d.UnixTimestampMillis, DateTime.fromUniversalTime(2024, 6, 1, 12, 30, 0, 250).UnixTimestampMillis
        "#)
        .eval()
        .expect("local DateTime behavior");
    assert_eq!(local + (offset_at(local as i64 / 1000) * 1000) as f64, utc);
}

#[test]
fn datetime_codec_round_trip_and_range_validation() {
    let lua = runtime();
    let tag = json!({"$datetime": 1_577_934_245_006i64});
    let decoded = values::from_json(&lua, &tag).expect("DateTime decode");
    assert_eq!(
        values::to_json(&lua, &decoded).expect("DateTime encode"),
        tag
    );
    assert!(values::from_json(&lua, &json!({"$datetime": 1_000_000_000_000_000i64})).is_err());
    // Sub-millisecond times keep their microseconds.
    let us = json!({"$datetime_us": -500i64});
    let decoded = values::from_json(&lua, &us).expect("microsecond DateTime decode");
    assert_eq!(values::to_json(&lua, &decoded).expect("DateTime encode"), us);
    lua.globals().set("d", decoded).unwrap();
    let (ms, second, milli): (f64, i64, i64) = lua
        .load("local u = d:ToUniversalTime() return d.UnixTimestampMillis, u.Second, u.Millisecond")
        .eval()
        .unwrap();
    assert_eq!((ms, second, milli), (0.0, 59, 999));
    assert!(values::from_json(&lua, &json!({"$datetime_us": 253_402_300_800_000_000i64})).is_err());
}

#[test]
fn datetime_keeps_microseconds_like_roblox() {
    // Every expectation below was checked on a Roblox server (UTC host).
    let lua = runtime();
    if offset_at(0) != 0 || super::local_offset_ms() != 0 {
        return; // the local-time lines assume UTC
    }
    lua.load(
        r#"
        local I, M = DateTime.fromIsoDate, DateTime.fromUnixTimestampMillis
        local function f(d, local_)
            local t = if local_ then d:ToLocalTime() else d:ToUniversalTime()
            return string.format("%d-%02d-%02d %02d:%02d:%02d.%03d", t.Year, t.Month, t.Day, t.Hour, t.Minute, t.Second, t.Millisecond)
        end
        local a = I("1969-12-31T23:59:59.9995Z")
        assert(a.UnixTimestampMillis == 0 and a.UnixTimestamp == 0 and tostring(a) == "0")
        assert(a:ToIsoDate() == "1969-12-31T23:59:59Z")
        assert(f(a) == "1969-12-31 23:59:59.999")
        assert(a ~= M(0) and a == I("1969-12-31T23:59:59.9995Z"))
        assert(a:FormatUniversalTime("ss.SSS", "en-us") == "59.999")
        assert(I("2020-01-01T00:00:00.0001Z") ~= M(1577836800000))
        assert(I("2020-01-01T00:00:00.0000019Z") == I("2020-01-01T00:00:00.000001Z"))
        local c = I("1969-12-31T23:59:59.0001Z")
        assert(c.UnixTimestampMillis == -999 and c.UnixTimestamp == 0 and f(c) == "1969-12-31 23:59:59.000")
        assert(I("1969-12-31T23:59:58.5Z").UnixTimestamp == -1)
        assert(M(-999).UnixTimestamp == 0 and M(-1001).UnixTimestamp == -1)
        assert(M(1.5) == M(1) and M(-1.5) == M(-1) and DateTime.fromUnixTimestamp(1.5) == DateTime.fromUnixTimestamp(1))
        -- Local time: (-1 s, 0) from an ISO or universal time reads as
        -- 1970-01-01 local; from milliseconds it does not.
        assert(f(a, true) == "1970-01-01 00:00:00.999" and f(c, true) == "1970-01-01 00:00:00.000")
        assert(a:FormatLocalTime("YYYY-MM-DD HH:mm:ss.SSS", "en-us") == "1970-01-01 00:00:00.999")
        assert(f(I("1969-12-31T23:59:58.9999Z"), true) == "1969-12-31 23:59:58.999")
        assert(f(DateTime.fromUniversalTime(1969, 12, 31, 23, 59, 59, 500), true) == "1970-01-01 00:00:00.500")
        assert(f(M(-500), true) == "1969-12-31 23:59:59.500")
        assert(M(-500) == DateTime.fromUniversalTime(1969, 12, 31, 23, 59, 59, 500))
        assert(f(DateTime.fromLocalTime(1969, 12, 31, 23, 59, 59, 500), true) == "1969-12-31 23:59:59.500")
        "#,
    )
    .exec()
    .expect("microsecond DateTime");
}

#[test]
fn random_clone_seed_truncation_distributions_and_shuffle_are_deterministic() {
    let lua = runtime();
    let (same_seed, clone_next, in_range, same_shuffle): (bool, bool, bool, bool) = lua
        .load(
            r#"
            local a = Random.new(123.9)
            local b = Random.new(123)
            local sameSeed = a:NextNumber() == b:NextNumber()
            local c = a:Clone()
            local cloneNext = a:NextNumber() == c:NextNumber()
            local n = a:NextInteger(9, -4)
            local inRange = n >= -4 and n <= 9
            local x, y = Random.new(7), Random.new(7)
            local ax, ay = {1,2,3,4,5,6}, {1,2,3,4,5,6}
            x:Shuffle(ax); y:Shuffle(ay)
            local sameShuffle = true
            for i=1,#ax do if ax[i] ~= ay[i] then sameShuffle = false end end
            return sameSeed, cloneNext, inRange, sameShuffle
        "#,
        )
        .eval()
        .expect("Random compatibility behavior");
    assert!(same_seed && clone_next && in_range && same_shuffle);
    let rejected: bool = lua
        .load("local r=Random.new(1); local frozen=table.freeze({1,2,3}); return not pcall(function() r:Shuffle(frozen) end)")
        .eval()
        .expect("frozen shuffle rejection");
    assert!(rejected);
}

#[test]
fn random_clone_forks_independent_midstream_state_and_next_unit_vector_is_spherical() {
    let lua = runtime();
    crate::rust_host::numeric::install(&lua).expect("Vector3 bindings");
    let ok: bool = lua
        .load(
            r#"
            local base = Random.new(20261127)
            assert(typeof(base) == "Random" and tostring(base) == "Random")
            assert(base == base)

            -- Advance internal PCG state across multiple generator methods before cloning.
            local _ = base:NextNumber()
            local _ = base:NextInteger(-500, 500)
            local _ = base:NextUnitVector()

            local fork1 = base:Clone()
            local fork2 = base:Clone()
            assert(typeof(fork1) == "Random")
            -- Roblox compares Random by state, so fresh clones are == but distinct.
            assert(not rawequal(base, fork1) and base == fork1 and fork1 == fork2)

            -- Advancing fork1 must match base step-for-step while leaving fork2 untouched!
            for step = 1, 16 do
                assert(base:NextNumber() == fork1:NextNumber(), "NextNumber diverged at " .. step)
                assert(base:NextNumber(-100.5, 250.25) == fork1:NextNumber(-100.5, 250.25))
                assert(base:NextInteger(-2147483648, 2147483647) == fork1:NextInteger(-2147483648, 2147483647))
                local u1 = base:NextUnitVector()
                local u2 = fork1:NextUnitVector()
                assert(u1 == u2, "NextUnitVector diverged at " .. step)
            end

            -- fork2 is still at the pre-loop checkpoint; cloning fork1 now forks post-loop state.
            local fresh = Random.new(20261127)
            fresh:NextNumber(); fresh:NextInteger(-500, 500); fresh:NextUnitVector()
            assert(fork2:NextNumber() == fresh:NextNumber())
            assert(fork2:NextUnitVector() == fresh:NextUnitVector())

            local arr_a, arr_b = {10, 20, 30, 40, 50, 60, 70}, {10, 20, 30, 40, 50, 60, 70}
            local fork3 = fork1:Clone()
            fork1:Shuffle(arr_a)
            fork3:Shuffle(arr_b)
            for i = 1, #arr_a do
                assert(arr_a[i] == arr_b[i])
            end
            assert(fork1:NextInteger(1, 1000000) == fork3:NextInteger(1, 1000000))

            -- NextUnitVector lies on the unit sphere across all 8 octants.
            local octants = {}
            for _ = 1, 256 do
                local v = base:NextUnitVector()
                assert(typeof(v) == "Vector3")
                local mag = math.sqrt(v.X * v.X + v.Y * v.Y + v.Z * v.Z)
                assert(math.abs(mag - 1.0) < 1e-5, "non-unit magnitude: " .. tostring(mag))
                local key = (if v.X >= 0 then 4 else 0) + (if v.Y >= 0 then 2 else 0) + (if v.Z >= 0 then 1 else 0)
                octants[key] = true
            end
            for octant = 0, 7 do
                assert(octants[octant], "missing octant " .. octant)
            end

            -- Argument & immutability validation
            -- Roblox ignores a second seed argument.
            assert(typeof(Random.new(1, 2)) == "Random")
            assert(not pcall(function() Random.new("bad") end))
            assert(not pcall(function() Random.new(math.huge) end))
            -- Roblox (checked): Clone and NextUnitVector ignore arguments.
            assert(typeof(base:Clone(1)) == "Random")
            assert(typeof(base:NextUnitVector(1)) == "Vector3")
            assert(not pcall(function() base:NextNumber(1) end))
            assert(not pcall(function() base:NextInteger(1) end))
            assert(not pcall(function() base.State = 1 end))
            return true
        "#,
        )
        .eval()
        .expect("Random:Clone and NextUnitVector verification");
    assert!(ok);
}

#[test]
fn datetime_boundary_years_iso_offsets_and_overflow_guards_hold() {
    let lua = runtime();
    let ok: bool = lua
        .load(
            r#"
            local min_utc = DateTime.fromUniversalTime(1400, 1, 1, 0, 0, 0, 0)
            local max_utc = DateTime.fromUniversalTime(9999, 12, 31, 23, 59, 59, 999)
            assert(min_utc.UnixTimestampMillis == -17987443200000)
            assert(max_utc.UnixTimestampMillis == 253402300799999)
            assert(min_utc:ToIsoDate() == "1400-01-01T00:00:00Z")
            assert(max_utc:ToIsoDate() == "9999-12-31T23:59:59Z")
            assert(min_utc == DateTime.fromUnixTimestampMillis(-17987443200000))
            assert(min_utc ~= max_utc)

            -- Local boundary dates roundtrip in every host UTC offset
            local min_local = DateTime.fromLocalTime(1400, 1, 1, 0, 0, 0, 0):ToLocalTime()
            local max_local = DateTime.fromLocalTime(9999, 12, 31, 23, 59, 59, 999):ToLocalTime()
            assert(min_local.Year == 1400 and min_local.Month == 1 and min_local.Day == 1 and min_local.Hour == 0)
            assert(max_local.Year == 9999 and max_local.Month == 12 and max_local.Day == 31 and max_local.Millisecond == 999)

            -- ISO-8601 offsets (checked on Roblox): "+0530" is 530 hours and
            -- fails, hour/minute overflow rolls forward, "+12:99" is 13:39.
            local colon_off = DateTime.fromIsoDate("2024-03-15T10:30:00+05:30")
            local expected_utc = DateTime.fromUniversalTime(2024, 3, 15, 5, 0, 0, 0)
            assert(colon_off == expected_utc)
            assert(DateTime.fromIsoDate("2024-03-15T10:30:00+0530") == nil)
            assert(DateTime.fromIsoDate("2024-03-15T25:00:00Z") == DateTime.fromUniversalTime(2024, 3, 16, 1))
            assert(DateTime.fromIsoDate("2024-03-15T10:60:00Z") == DateTime.fromUniversalTime(2024, 3, 15, 11))
            assert(DateTime.fromIsoDate("2024-03-15T10:00:00+12:99") == DateTime.fromUniversalTime(2024, 3, 14, 20, 21))

            -- Extreme component values error cleanly without integer overflow panics
            assert(not pcall(function() DateTime.fromUniversalTime(2024, 1, 1, 1e12, 1e12, 1e12, 1e12) end))
            assert(not pcall(function() DateTime.fromUniversalTime(1399, 12, 31) end))
            assert(not pcall(function() DateTime.fromUniversalTime(10000, 1, 1) end))
            assert(not pcall(function() min_utc.UnixTimestampMillis = 0 end))
            return true
        "#,
        )
        .eval()
        .expect("DateTime edge cases");
    assert!(ok);
}

#[test]
fn datetime_constructors_follow_roblox_argument_rules() {
    // Every expectation below was checked on a Roblox server.
    let lua = runtime();
    lua.load(
        r#"
        local function ms(f, ...) return f(...).UnixTimestampMillis end
        local function err(f, ...) local ok, e = pcall(f, ...) assert(not ok) return tostring(e) end
        assert(ms(DateTime.fromUnixTimestamp) == 0 and ms(DateTime.fromUnixTimestamp, "5") == 5000)
        assert(ms(DateTime.fromUnixTimestamp, 1, "x") == 1000)
        assert(err(DateTime.fromUnixTimestamp, nil) == "invalid argument #1 to 'fromUnixTimestamp' (number expected, got nil)")
        assert(string.find(err(DateTime.fromUnixTimestamp, 0/0), "UnixTimestamp should be between -17987443200 and 253402300799.", 1, true))
        assert(ms(DateTime.fromUnixTimestampMillis, -1.5) == -1)
        assert(ms(DateTime.fromUniversalTime, "2020", "3", "4") == 1583280000000)
        assert(err(DateTime.fromUniversalTime, 2020, nil) == "invalid argument #2 to 'fromUniversalTime' (number expected, got nil)")
        assert(err(DateTime.fromUniversalTime, 10000, 1, 1) == "Over the max DateTime supported: 9999-12-31T23:59:59Z")
        assert(err(DateTime.fromUniversalTime, 1400, 1, 1, -1) == "Below the min DateTime supported: 1400-01-01T00:00:00Z")
        assert(err(DateTime.fromUniversalTime, 2020, 1, 1, 0/0) == "Below the min DateTime supported: 1400-01-01T00:00:00Z")
        assert(string.find(err(DateTime.fromUniversalTime, 2020, 2, 30), "Fields out of range.", 1, true))
        assert(ms(DateTime.fromUniversalTime, 2020, 1, 1, -1.5) == 1577833200000)
        assert(ms(DateTime.fromUniversalTime, 2020, 1, 1, 1, -30) == 1577831400000)
        assert(ms(DateTime.fromUniversalTime, 2020, 1, 1, 0, 0, 0, 2^31 - 1) == 1577836799999)
        assert(ms(DateTime.fromUniversalTime, 2020, 1, 1, 0, 0, 0, 1e15) == 1577836800000)
        assert(DateTime.fromIsoDate() == nil and DateTime.fromIsoDate(5) == nil)
        assert(err(DateTime.fromIsoDate, true) == "invalid argument #1 to 'fromIsoDate' (string expected, got boolean)")
        "#,
    )
    .exec()
    .expect("DateTime constructor rules");
}

#[test]
fn from_iso_date_matches_roblox_boost_parser() {
    // Every expectation below was checked on a Roblox server.
    let cases: &[(&[u8], Option<i64>)] = &[
        (b"2020-01-01T00:00:00Z", Some(1577836800000)),
        (b" \t2020-01-01T00:00:00Z", Some(1577836800000)),
        (b"2020/01/01x00:00:00Z", Some(1577836800000)),
        (b"2020-1-01T00:00:00Z", Some(1577836800000)),
        (b"2020- 1-01", Some(1577836800000)),
        (b"20200101", Some(1601510400000)),
        (b"2020", Some(1577836800000)),
        (b"202", None),
        (b"", None),
        (b"   ", None),
        (b"2020\x0001-01", Some(1577836800000)),
        (b"2020-01-01T0:00:00Z", None),
        (b"2020-01-1T00:00:00Z", None),
        (b"2020-01-01T25:00:00Z", Some(1577926800000)),
        (b"2020-01-01T00:99:00Z", Some(1577842740000)),
        (b"2020-01-01T00:00:99Z", Some(1577836899000)),
        (b"9999-12-31T24:00:00Z", None),
        (b"9999-12-31T24:00:00+01:00", Some(253402297200000)),
        (b"9999-12-31T23:59:59.999999Z", Some(253402300799999)),
        (b"1400-01-01T00:00:00+00:01", None),
        (b"1400-01-01T00:00:00-12:00", Some(-17987400000000)),
        (b"2021-02-29", None),
        (b"2020-01-01T00:00:00.1234Z", Some(1577836800123)),
        (b"1969-12-31T23:59:59.9995Z", Some(0)),
        (b"1969-12-31T23:59:59.0005Z", Some(-999)),
        (b"2020-01-01T00:00:00,5Z", None),
        (b"2020-01-01T00:00:00.1.2Z", None),
        (b"2020-01-01T00:00:001", Some(1577833200000)),
        (b"2020-01-01T00:00:00Zjunk", Some(1577836800000)),
        (b"2020-01-01T00:00:00Z +01", Some(1577836800000)),
        (b"2020-01-01T00:00:00+01", Some(1577833200000)),
        (b"2020-01-01T00:00:00+0100", None),
        (b"2020-01-01T00:00:00+00:60", Some(1577833200000)),
        (b"2020-01-01T00:00:00+14:00", Some(1577786400000)),
        (b"2020-01-01T00:00:00+14:00:00.000001", None),
        (b"2020-01-01T00:00:00-23:59", None),
        (b"2020-01-01T00:00:00+1.5", Some(1577832900000)),
        (b"2020-01-01T00:00:00+0:0:0:5", Some(1577836799500)),
        (b"2020-01-01T00:00:00Z--5", Some(1577854800000)),
        (b"2020-01-01T00:00:00Z+-5", None),
        (b"2020-01-01T00:00:00+01abc", None),
        (b"2020-01-01T00:00:00\xc3\xa9", None),
        (b"maximum-date-time", Some(253402300799999)),
        (b" MINIMUM-DATE-TIMEjunk", Some(-17987443200000)),
        (b"2020-01-01T1minimum-date-time", Some(-17987443200000)),
        (b"20minimum-date-time", None),
        (b"+infinity", None),
        (b"not-a-date-time", None),
        // POSIX TZ strings with daylight saving rules.
        (b"2020-01-01T00:00:00EST-5EDT,M3.2.0,M11.1.0", Some(1577854800000)),
        (b"2020-07-01T00:00:00EST-5EDT,M3.2.0,M11.1.0", Some(1593576000000)),
        (b"2020-03-08T02:30:00EST-5EDT,M3.2.0,M11.1.0", None),
        (b"2020-11-01T01:30:00EST-5EDT,M3.2.0,M11.1.0", None),
        (b"2020-07-01T00:00:00EST-5EDT,M3.2.0", None),
        (b"2020-07-01T00:00:00EST-5EDT+2,M3.2.0,M11.1.0", Some(1593572400000)),
        (b"2020-03-08T02:30:00X-5Y-0:30,M3.2.0,M11.1.0", Some(1583654400000)),
        (b"2020-04-05T02:30:00X+10Y,M10.1.0,M4.1.0", Some(1586017800000)),
        (b"2020-06-24T12:00:00X+1Y,M6.5.3,M11.1.0", Some(1592992800000)),
        (b"2020-07-01T00:00:00X+1Y,M7,M11.1.0", None),
        (b"2020-07-01T00:00:00X+1Y,M7.1,M11.1.0", Some(1593558000000)),
        (b"2020-07-01T00:00:00X+1Y,J31,J300", None),
        (b"2020-07-01T00:00:00X+1Y,J364,J365", Some(1593558000000)),
        (b"2021-07-01T00:00:00X+1Y,59,299", None),
        (b"2020-07-01T00:00:00X+1Y+24,M3.2.0,M11.1.0", None),
        (b"9999-07-01T00:00:00X+1Y,M3.200.0,M11.1.0", None),
        (b"9999-12-31T23:00:00X+1Y,M12.5.0,M12.5.6", Some(253402290000000)),
    ];
    for &(input, want) in cases {
        // parse_iso gives microseconds; the vectors are UnixTimestampMillis.
        assert_eq!(super::parse_iso(input).map(|us| us / 1000), want, "{:?}", String::from_utf8_lossy(input));
    }
}
