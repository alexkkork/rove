//! How a script's write to a number property is stored, the way a real 0.751 client
//! stores it. The table comes from write/readback sweeps on the real Mac client
//! (0.751.0.7511587, place 192800, 23 Dec 2026): every scriptable float, double, int
//! and int64 property of the 363 classes a script can create, of every service and of
//! replicated instances, written 0.5, 12345.678, -3.5, "7.5", 0, 1e300, -1e300, NaN,
//! 0.75, -12345.678, 1e6, 2.5, -2.5, 0.0001, -0.25 and 4.75 (ints: 7, 12345.678, -3,
//! "9", 3e9, 0, -3e9, NaN, 5, -3.7, 2.5, -2.5, 1e300, 2^31, 2^32+5, 3.7, -1), each
//! read back.
//!
//! Every number first takes its type's conversion: float rounds to float32, int
//! truncates to int32 and int64 rounds half away from zero, both saturating with NaN
//! becoming 0 (the Mac client's arm64 conversions: `Frame.ZIndex = 3e9` reads
//! 2147483647, `= 0/0` reads 0). A rule then bounds the result. A class takes the rule
//! of the nearest class in its chain that lists one, so `BasePart` rows cover every
//! part and a subclass row overrides them (Terrain's fixed physics values).

use serde_json::Value as Json;
use std::collections::HashMap;
use std::sync::OnceLock;

/// What a value past a bound does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Out {
    /// It becomes the bound.
    Clamp,
    /// The write is ignored: the property keeps its value.
    Keep,
}

/// What an infinite value does (a float property's 1e300 is infinite once rounded).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Inf {
    /// The bounds decide, as for a finite value (with no bound it is stored).
    Bounds,
    /// The write is ignored.
    Keep,
}

/// What NaN does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Nan {
    Store,
    /// It becomes the lower bound.
    Lo,
    /// The write is ignored.
    Keep,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Rule {
    /// Writes are ignored: the property keeps its value.
    Ignore,
    Float { lo: f64, hi: f64, below: Out, above: Out, inf: Inf, nan: Nan },
    /// An int or int64 property held to lo..=hi: below lo becomes lo.
    Int { lo: i64, hi: i64, above: Out },
    /// A float property that stores whole numbers: clamped to lo..=hi, then truncated
    /// (NaN, which no bound catches, becomes 0). `SmoothingAngle = 7.5` reads 7.
    WholeClamped { lo: f64, hi: f64 },
    /// A float property that stores an int32, then clamps it: GUI TextSize (NaN gives
    /// 0 and so 1, 1e300 gives 2147483647 and so 100). The number is a float32 first:
    /// 99.99999999 reads 100 (real 0.751 client, 23 Dec 2026).
    IntClamped { lo: i64, hi: i64 },
    /// An int property whose negative values fail with this message (%C is the class,
    /// %P the property).
    NonNegative(&'static str),
    /// A float property whose values at or below 0 fail with this message.
    Positive(&'static str),
    /// Lighting.ClockTime: hours in 0..24, kept to whole seconds; anything else is 0.
    ClockTime,
    /// A float held to lo..=the current value of another property (Health under
    /// MaxHealth, the minimum zoom under the maximum); NaN is stored.
    UpTo { lo: f64, hi: &'static str },
    /// A float held to lo..=hi and then to at least the current value of another
    /// property (the maximum zoom over the minimum); NaN is stored.
    AtLeast { lo: f64, hi: f64, floor: &'static str },
    /// TextBox CursorPosition and SelectionStart: -1, or 1..=the text's length + 1.
    Cursor,
}

/// What a write does.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Outcome {
    Store(f64),
    Keep,
    Fail(String),
}

const fn f(lo: f64, hi: f64, below: Out, above: Out, inf: Inf, nan: Nan) -> Rule {
    Rule::Float { lo, hi, below, above, inf, nan }
}

/// Rules written by hand: shapes the measured rows cannot express.
static SPECIAL: &[(&str, &str, Rule)] = &[
    ("TextLabel", "TextSize", Rule::IntClamped { lo: 1, hi: 100 }),
    ("TextButton", "TextSize", Rule::IntClamped { lo: 1, hi: 100 }),
    ("TextBox", "TextSize", Rule::IntClamped { lo: 1, hi: 100 }),
    ("GetTextBoundsParams", "Size", Rule::WholeClamped { lo: 1.0, hi: 100.0 }),
    ("PartOperation", "SmoothingAngle", Rule::WholeClamped { lo: 0.0, hi: 180.0 }),
    (
        "UIAspectRatioConstraint",
        "AspectRatio",
        Rule::Positive("%C.%P set to a non-positive value. Value must be a positive."),
    ),
    ("UIGridLayout", "FillDirectionMaxCells", Rule::NonNegative("%C.%P must be set to a non-negative number")),
    ("Debris", "MaxItems", Rule::NonNegative("DebrisService %P must be greater than 0")),
    ("Lighting", "ClockTime", Rule::ClockTime),
    ("Humanoid", "Health", Rule::UpTo { lo: 0.0, hi: "MaxHealth" }),
    ("Player", "CameraMinZoomDistance", Rule::UpTo { lo: 0.5, hi: "CameraMaxZoomDistance" }),
    ("StarterPlayer", "CameraMinZoomDistance", Rule::UpTo { lo: 0.5, hi: "CameraMaxZoomDistance" }),
    // Real 0.751 client (23 Dec 2026): with the minimum at 10, a maximum of 5 reads 10;
    // with it at 2, a maximum of 1 reads 2.
    (
        "Player",
        "CameraMaxZoomDistance",
        Rule::AtLeast { lo: 0.5, hi: 100000.0, floor: "CameraMinZoomDistance" },
    ),
    (
        "StarterPlayer",
        "CameraMaxZoomDistance",
        Rule::AtLeast { lo: 0.5, hi: 100000.0, floor: "CameraMinZoomDistance" },
    ),
    ("TextBox", "CursorPosition", Rule::Cursor),
    ("TextBox", "SelectionStart", Rule::Cursor),
    // The real client stores a first NaN and keeps the value on a second one; only
    // the bounds are modelled.
    ("WrapLayer", "Puffiness", f(-1.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("WrapTarget", "Stiffness", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
];

/// Rules fitted to the sweeps, one row per declaring class and property.
static MEASURED: &[(&str, &str, Rule)] = &[
    ("AirController", "BalanceMaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AirController", "BalanceSpeed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("AirController", "MoveMaxForce", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AirController", "TurnMaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AirController", "TurnSpeedFactor", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("AlignOrientation", "MaxAngularVelocity", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AlignOrientation", "MaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AlignOrientation", "Responsiveness", f(5.0, 200.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("AlignPosition", "MaxForce", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AlignPosition", "MaxVelocity", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AlignPosition", "Responsiveness", f(5.0, 200.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("AngularVelocity", "MaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AnimationConstraint", "AngularDamping", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AnimationConstraint", "AngularStrength", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AnimationConstraint", "LinearDamping", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AnimationConstraint", "LinearStrength", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AnimationConstraint", "MaxForce", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AnimationConstraint", "MaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AnimationPlayer", "Speed", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("AnimationPlayer", "TimePosition", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Atmosphere", "Density", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Atmosphere", "Glare", f(0.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Atmosphere", "Haze", f(0.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Atmosphere", "Offset", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Atmosphere", "StartDistance", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AudioChorus", "Depth", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioChorus", "Mix", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioChorus", "Rate", f(0.0, 20.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioCompressor", "Attack", f(9.999999747378752e-05, 0.5, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioCompressor", "MakeupGain", f(-30.0, 30.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioCompressor", "Ratio", f(1.0, 50.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioCompressor", "Release", f(0.009999999776482582, 5.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioCompressor", "Threshold", f(-60.0, 0.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioDeviceInput", "Volume", f(0.0, 3.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioDistortion", "Level", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioEcho", "DelayTime", f(0.0010000000474974513, 5.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioEcho", "DryLevel", f(-80.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioEcho", "Feedback", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioEcho", "RampTime", f(0.0, 60000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioEcho", "WetLevel", f(-80.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioEqualizer", "HighGain", f(-80.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioEqualizer", "LowGain", f(-80.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioEqualizer", "MidGain", f(-80.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioFader", "Volume", f(0.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioFilter", "Frequency", f(20.0, 22000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AudioFilter", "Gain", f(-30.0, 30.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioFilter", "Q", f(0.10000000149011612, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioFlanger", "Depth", f(0.009999999776482582, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioFlanger", "Mix", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioFlanger", "Rate", f(0.0, 20.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioGate", "Attack", f(0.0010000000474974513, 5.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioGate", "Release", f(0.0010000000474974513, 5.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioLimiter", "MaxLevel", f(-12.0, 0.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioLimiter", "Release", f(0.0010000000474974513, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioPitchShifter", "Pitch", f(0.5, 2.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioPlayer", "PlaybackSpeed", f(0.0, 20.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioPlayer", "TimePosition", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioPlayer", "Volume", f(0.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioReverb", "DecayRatio", f(0.10000000149011612, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioReverb", "DecayTime", f(0.10000000149011612, 20.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioReverb", "Density", f(0.10000000149011612, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioReverb", "Diffusion", f(0.10000000149011612, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioReverb", "DryLevel", f(-80.0, 20.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioReverb", "EarlyDelayTime", f(0.0, 0.30000001192092896, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioReverb", "HighCutFrequency", f(20.0, 20000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AudioReverb", "LateDelayTime", f(0.0, 0.10000000149011612, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioReverb", "LowShelfFrequency", f(20.0, 20000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AudioReverb", "LowShelfGain", f(-36.0, 12.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioReverb", "ReferenceFrequency", f(20.0, 20000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("AudioReverb", "WetLevel", f(-80.0, 20.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioTextToSpeech", "Pitch", f(-12.0, 12.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioTextToSpeech", "PlaybackSpeed", f(0.0, 20.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioTextToSpeech", "Speed", f(0.5, 2.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioTextToSpeech", "TimePosition", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioTextToSpeech", "Volume", f(0.0, 3.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioTremolo", "Depth", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioTremolo", "Duty", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioTremolo", "Frequency", f(0.0, 20.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioTremolo", "Shape", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioTremolo", "Skew", f(-1.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioTremolo", "Square", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("AudioWindSynthesizer", "Volume", f(0.0, 3.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("BallSocketConstraint", "MaxFrictionTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("BallSocketConstraint", "Radius", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("BallSocketConstraint", "Restitution", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("BallSocketConstraint", "TwistLowerAngle", f(-180.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("BallSocketConstraint", "TwistUpperAngle", f(-180.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("BallSocketConstraint", "UpperAngle", f(0.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("BasePart", "CollisionGroupId", Rule::Int { lo: -1, hi: 31, above: Out::Clamp }),
    ("BasePart", "Elasticity", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("BasePart", "Friction", f(0.0, 2.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("BasePart", "RootPriority", Rule::Int { lo: -127, hi: 127, above: Out::Clamp }),
    ("Beam", "Brightness", f(0.0, 10000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Beam", "LightEmission", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Beam", "LightInfluence", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Beam", "LocalTransparencyModifier", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Beam", "Segments", Rule::Int { lo: 1, hi: 1000, above: Out::Clamp }),
    ("Beam", "TextureLength", f(0.10000000149011612, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Beam", "Width0", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Beam", "Width1", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("BillboardGui", "Brightness", f(0.0, 10000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("BillboardGui", "DistanceLowerLimit", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("BillboardGui", "DistanceStep", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("BubbleChatConfiguration", "TextSize", Rule::Int { lo: 1, hi: 100, above: Out::Clamp }),
    ("Camera", "FieldOfView", f(1.0, 120.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Camera", "OrthographicSize", Rule::Ignore),
    ("Camera", "ViewStretch", Rule::Ignore),
    ("CanvasGroup", "GroupTransparency", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ChannelTabsConfiguration", "TextSize", Rule::Int { lo: 1, hi: 100, above: Out::Clamp }),
    ("ChatInputBarConfiguration", "TextSize", Rule::Int { lo: 1, hi: 100, above: Out::Clamp }),
    ("ChatWindowConfiguration", "HeightScale", f(0.5, 2.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ChatWindowConfiguration", "TextSize", Rule::Int { lo: 1, hi: 100, above: Out::Clamp }),
    ("ChatWindowConfiguration", "WidthScale", f(0.5, 2.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ChorusSoundEffect", "Depth", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("ChorusSoundEffect", "Mix", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("ChorusSoundEffect", "Rate", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("ClimbController", "AccelerationTime", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("ClimbController", "BalanceMaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("ClimbController", "BalanceSpeed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("ClimbController", "MoveMaxForce", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Clouds", "Cover", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Clouds", "Density", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ColorCorrectionEffect", "ColorLutIntensity", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("CompressorSoundEffect", "Attack", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("CompressorSoundEffect", "GainMakeup", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("CompressorSoundEffect", "Ratio", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("CompressorSoundEffect", "Release", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("CompressorSoundEffect", "Threshold", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("ControllerBase", "MoveSpeedFactor", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("ControllerManager", "BaseMoveSpeed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("ControllerManager", "BaseTurnSpeed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("ControllerPartSensor", "LadderSearchHeight", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("ControllerPartSensor", "LadderSearchOffset", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("ControllerPartSensor", "SearchDistance", f(f64::NEG_INFINITY, 15000.0, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("CylinderHandleAdornment", "Angle", f(0.0, 360.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("CylindricalConstraint", "AngularResponsiveness", f(5.0, 200.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("CylindricalConstraint", "AngularRestitution", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("CylindricalConstraint", "AngularSpeed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("CylindricalConstraint", "InclinationAngle", f(-180.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("CylindricalConstraint", "LowerAngle", f(-180.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("CylindricalConstraint", "MotorMaxAngularAcceleration", f(0.0, 500000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("CylindricalConstraint", "MotorMaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("CylindricalConstraint", "ServoMaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("CylindricalConstraint", "UpperAngle", f(-180.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Decal", "EmissiveStrength", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Decal", "LocalTransparencyModifier", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Decal", "Rotation", f(0.0, 360.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Decal", "Shiny", f(9.999999747378752e-05, f64::INFINITY, Out::Keep, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Decal", "Specular", f(0.0, f64::INFINITY, Out::Keep, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("DepthOfFieldEffect", "FarIntensity", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("DepthOfFieldEffect", "FocusDistance", f(0.0, 500.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("DepthOfFieldEffect", "InFocusRadius", f(-500.0, 500.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("DepthOfFieldEffect", "NearIntensity", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Dialog", "TriggerDistance", f(0.0, 400.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("DistortionSoundEffect", "Level", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("DragDetector", "MaxDragAngle", f(-180.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("DragDetector", "MaxForce", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("DragDetector", "MaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("DragDetector", "MinDragAngle", f(-180.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("DragDetector", "TrackballRadialPullFactor", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("DragDetector", "TrackballRollFactor", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("EchoSoundEffect", "Delay", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("EchoSoundEffect", "DryLevel", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("EchoSoundEffect", "Feedback", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("EchoSoundEffect", "WetLevel", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("EqualizerSoundEffect", "HighGain", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("EqualizerSoundEffect", "LowGain", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("EqualizerSoundEffect", "MidGain", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Explosion", "BlastRadius", f(0.0, 100.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Explosion", "DestroyJointRadiusPercent", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Explosion", "LocalTransparencyModifier", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "ChinRaiser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "ChinRaiserUpperLip", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "Corrugator", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "EyesLookDown", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "EyesLookLeft", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "EyesLookRight", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "EyesLookUp", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "FlatPucker", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "Funneler", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "JawDrop", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "JawLeft", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "JawRight", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftBrowLowerer", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftCheekPuff", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftCheekRaiser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftDimpler", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftEyeClosed", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftEyeUpperLidRaiser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftInnerBrowRaiser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftLipCornerDown", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftLipCornerPuller", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftLipStretcher", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftLowerLipDepressor", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftNoseWrinkler", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftOuterBrowRaiser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LeftUpperLipRaiser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LipPresser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LipsTogether", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "LowerLipSuck", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "MouthLeft", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "MouthRight", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "Pucker", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightBrowLowerer", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightCheekPuff", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightCheekRaiser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightDimpler", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightEyeClosed", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightEyeUpperLidRaiser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightInnerBrowRaiser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightLipCornerDown", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightLipCornerPuller", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightLipStretcher", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightLowerLipDepressor", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightNoseWrinkler", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightOuterBrowRaiser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "RightUpperLipRaiser", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "TongueDown", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "TongueOut", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "TongueUp", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FaceControls", "UpperLipSuck", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Fire", "Heat", f(-25.0, 25.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Fire", "LocalTransparencyModifier", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Fire", "Size", f(2.0, 30.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Fire", "size", f(2.0, 30.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("FlangeSoundEffect", "Depth", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("FlangeSoundEffect", "Mix", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("FlangeSoundEffect", "Rate", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("FloorWire", "StudsBetweenTextures", f(9.999999747378752e-05, f64::INFINITY, Out::Keep, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("GroundController", "AccelerationLean", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("GroundController", "AccelerationTime", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("GroundController", "BalanceMaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("GroundController", "BalanceSpeed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("GroundController", "DecelerationTime", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("GroundController", "Friction", f(0.0, 2.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("GroundController", "FrictionWeight", f(0.0, 100.0, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("GroundController", "GroundOffset", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("GroundController", "StandForce", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("GroundController", "StandSpeed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("GroundController", "TurnSpeedFactor", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("GuiObject", "BorderSizePixel", Rule::Int { lo: 0, hi: 100, above: Out::Clamp }),
    ("HandleAdornment", "ZIndex", Rule::Int { lo: i64::MIN, hi: 10, above: Out::Keep }),
    ("HapticEffect", "Radius", f(0.10000000149011612, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("HingeConstraint", "AngularResponsiveness", f(5.0, 200.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("HingeConstraint", "AngularSpeed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("HingeConstraint", "LowerAngle", f(-180.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("HingeConstraint", "MotorMaxAcceleration", f(0.0, 500000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("HingeConstraint", "MotorMaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("HingeConstraint", "Radius", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("HingeConstraint", "Restitution", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("HingeConstraint", "ServoMaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("HingeConstraint", "UpperAngle", f(-180.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Humanoid", "HealthDisplayDistance", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Humanoid", "HipHeight", f(-2048.0, 2048.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Humanoid", "JumpHeight", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Humanoid", "JumpPower", f(0.0, 1000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Humanoid", "MaxHealth", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Humanoid", "MaxSlopeAngle", f(0.0, 89.9000015258789, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Humanoid", "NameDisplayDistance", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Humanoid", "WalkSpeed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Humanoid", "maxHealth", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("ImageButton", "ImageTransparency", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ImageLabel", "ImageTransparency", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("InputActionLabel", "ImageTransparency", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("InputActionLabel", "TextSize", f(1.0, 200.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("InputActionLabel", "TextTransparency", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("InputBinding", "PointerIndex", Rule::Int { lo: 0, hi: 10, above: Out::Clamp }),
    ("InputBinding", "PressedThreshold", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("InputBinding", "ReleasedThreshold", f(0.0, 0.5, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("InputBinding", "ResponseCurve", f(1.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Light", "Brightness", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Lighting", "AmbientOcclusionIntensity", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Lighting", "EnvironmentDiffuseScale", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Lighting", "EnvironmentSpecularScale", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Lighting", "ShadowSoftness", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("LineForce", "MaxForce", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("MaterialVariant", "EmissiveStrength", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("MaterialVariant", "StudsPerTile", f(9.999999747378752e-05, f64::INFINITY, Out::Keep, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ParticleEmitter", "Brightness", f(0.0, 10000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ParticleEmitter", "FlipbookSizeX", Rule::Int { lo: 1, hi: 64, above: Out::Clamp }),
    ("ParticleEmitter", "FlipbookSizeY", Rule::Int { lo: 1, hi: 64, above: Out::Clamp }),
    ("ParticleEmitter", "LocalTransparencyModifier", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ParticleEmitter", "TimeScale", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ParticleEmitter2D", "Blend", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ParticleEmitter2D", "Brightness", f(0.0, 10000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ParticleEmitter2D", "FlipbookSizeX", Rule::Int { lo: 1, hi: 64, above: Out::Clamp }),
    ("ParticleEmitter2D", "FlipbookSizeY", Rule::Int { lo: 1, hi: 64, above: Out::Clamp }),
    ("ParticleEmitter2D", "TimeScale", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Path2D", "Thickness", f(0.0, 100.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("PathfindingService", "EmptyCutoff", Rule::Ignore),
    ("PitchShiftSoundEffect", "Octave", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Player", "HealthDisplayDistance", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Player", "NameDisplayDistance", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("PointLight", "Range", f(0.0, 120.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Pose", "MaskWeight", Rule::Ignore),
    ("ProximityPromptService", "MaxIndicatorsVisible", Rule::Int { lo: 0, hi: 64, above: Out::Clamp }),
    ("PyramidHandleAdornment", "Sides", Rule::Int { lo: 3, hi: 32, above: Out::Clamp }),
    ("ReverbSoundEffect", "DecayTime", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("ReverbSoundEffect", "Density", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("ReverbSoundEffect", "Diffusion", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("ReverbSoundEffect", "DryLevel", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("ReverbSoundEffect", "WetLevel", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("RodConstraint", "Length", f(0.20000000298023224, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("RodConstraint", "LimitAngle0", f(0.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("RodConstraint", "LimitAngle1", f(0.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("RodConstraint", "Thickness", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("RopeConstraint", "Length", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("RopeConstraint", "Restitution", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("RopeConstraint", "Thickness", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("RopeConstraint", "WinchForce", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("RopeConstraint", "WinchResponsiveness", f(5.0, 200.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("RopeConstraint", "WinchSpeed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("RopeConstraint", "WinchTarget", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("ScrollingFrame", "ScrollBarImageTransparency", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("ScrollingFrame", "ScrollBarThickness", Rule::Int { lo: 0, hi: i64::MAX, above: Out::Clamp }),
    ("SkateboardPlatform", "Steer", Rule::Int { lo: -1, hi: 1, above: Out::Clamp }),
    ("SkateboardPlatform", "Throttle", Rule::Int { lo: -1, hi: 1, above: Out::Clamp }),
    ("Sky", "MoonAngularSize", f(0.0, 60.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Sky", "StarCount", Rule::Int { lo: 0, hi: 5000, above: Out::Clamp }),
    ("Sky", "SunAngularSize", f(0.0, 60.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SlidingBallConstraint", "MotorMaxAcceleration", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SlidingBallConstraint", "MotorMaxForce", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SlidingBallConstraint", "Restitution", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SlidingBallConstraint", "ServoMaxForce", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SlidingBallConstraint", "Size", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SlidingBallConstraint", "Speed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Smoke", "LocalTransparencyModifier", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Smoke", "Opacity", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Smoke", "RiseVelocity", f(-25.0, 25.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Smoke", "Size", f(0.10000000149011612, 100.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Sound", "EmitterSize", f(0.0, 3.4028234663852886e+38, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Sound", "MaxDistance", f(0.0, 3.4028234663852886e+38, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Sound", "MinDistance", f(0.0, 3.4028234663852886e+38, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Sound", "Pitch", f(0.0, 20.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Sound", "PlaybackSpeed", f(0.0, 20.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Sound", "RollOffMaxDistance", f(0.0, 3.4028234663852886e+38, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Sound", "RollOffMinDistance", f(0.0, 3.4028234663852886e+38, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Sound", "TimePosition", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Sound", "Volume", f(0.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("SoundGroup", "Volume", f(0.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("SoundService", "DistanceFactor", f(0.0, 3.4028234663852886e+38, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("SoundService", "DopplerScale", f(0.0010000000474974513, 3.4028234663852886e+38, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("SoundService", "RolloffScale", f(0.0010000000474974513, 3.4028234663852886e+38, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Sparkles", "LocalTransparencyModifier", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SpotLight", "Angle", f(0.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SpotLight", "Range", f(0.0, 120.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SpringConstraint", "Coils", f(0.0, 8.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SpringConstraint", "Damping", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SpringConstraint", "FreeLength", f(0.10000000149011612, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SpringConstraint", "MaxForce", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SpringConstraint", "MaxLength", f(0.10000000149011612, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SpringConstraint", "MinLength", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SpringConstraint", "Radius", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SpringConstraint", "Stiffness", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SpringConstraint", "Thickness", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("StarterPlayer", "HealthDisplayDistance", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("StarterPlayer", "NameDisplayDistance", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("SurfaceAppearance", "EmissiveStrength", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SurfaceGui", "Brightness", f(0.0, 10000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SurfaceGui", "MaxDistance", f(0.0, 9.999999680285692e+37, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SurfaceGui", "PixelsPerStud", f(1.0, 10000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SurfaceLight", "Angle", f(0.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SurfaceLight", "Range", f(0.0, 120.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("SwimController", "AccelerationTime", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("SwimController", "PitchMaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("SwimController", "PitchSpeedFactor", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("SwimController", "RollMaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("SwimController", "RollSpeedFactor", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("Terrain", "Elasticity", Rule::Ignore),
    ("Terrain", "Friction", Rule::Ignore),
    ("Terrain", "GrassLength", f(0.10000000149011612, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Terrain", "Reflectance", Rule::Ignore),
    ("Terrain", "Transparency", Rule::Ignore),
    ("Terrain", "WaterReflectance", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Terrain", "WaterTransparency", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Terrain", "WaterWaveSize", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Terrain", "WaterWaveSpeed", f(0.0, 100.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("TerrainDetail", "EmissiveStrength", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("TerrainDetail", "StudsPerTile", f(9.999999747378752e-05, f64::INFINITY, Out::Keep, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("TextBox", "LineHeight", f(0.0, 3.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("TextBox", "MaxVisibleGraphemes", Rule::Int { lo: -1, hi: i64::MAX, above: Out::Clamp }),
    ("TextButton", "LineHeight", f(0.0, 3.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("TextButton", "MaxVisibleGraphemes", Rule::Int { lo: -1, hi: i64::MAX, above: Out::Clamp }),
    ("TextGenerator", "Temperature", f(0.4000000059604645, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("TextGenerator", "TopP", f(0.5, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("TextLabel", "LineHeight", f(0.0, 3.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("TextLabel", "MaxVisibleGraphemes", Rule::Int { lo: -1, hi: i64::MAX, above: Out::Clamp }),
    ("Texture", "StudsPerTileU", f(9.999999747378752e-05, f64::INFINITY, Out::Keep, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Texture", "StudsPerTileV", f(9.999999747378752e-05, f64::INFINITY, Out::Keep, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("TorsionSpringConstraint", "Coils", f(0.0, 8.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("TorsionSpringConstraint", "Damping", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("TorsionSpringConstraint", "MaxAngle", f(0.10000000149011612, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("TorsionSpringConstraint", "MaxTorque", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("TorsionSpringConstraint", "Radius", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("TorsionSpringConstraint", "Restitution", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("TorsionSpringConstraint", "Stiffness", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Trail", "Brightness", f(0.0, 10000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Trail", "Lifetime", f(0.009999999776482582, 20.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Trail", "LightEmission", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Trail", "LightInfluence", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Trail", "LocalTransparencyModifier", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Trail", "MaxLength", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Trail", "MinLength", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("Trail", "TextureLength", f(0.10000000149011612, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("TremoloSoundEffect", "Depth", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("TremoloSoundEffect", "Duty", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("TremoloSoundEffect", "Frequency", f(f64::NEG_INFINITY, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("UIBlur", "Transparency", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("UIDragDetector", "SelectionModeRotateSpeed", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("UIPageLayout", "TweenTime", f(0.009999999776482582, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("UIScale", "Scale", f(1.0000000116860974e-07, 1000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("UIShadow", "Transparency", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("UIStroke", "ZIndex", Rule::Int { lo: 0, hi: i64::MAX, above: Out::Clamp }),
    ("UITextSizeConstraint", "MaxTextSize", Rule::Int { lo: 1, hi: 100, above: Out::Clamp }),
    ("UITextSizeConstraint", "MinTextSize", Rule::Int { lo: 1, hi: 100, above: Out::Clamp }),
    ("UniversalConstraint", "MaxAngle", f(-180.0, 180.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("UniversalConstraint", "Radius", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Lo)),
    ("UniversalConstraint", "Restitution", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("UserInputService", "MouseDeltaSensitivity", f(-10.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("VehicleSeat", "Steer", Rule::Int { lo: -1, hi: 1, above: Out::Clamp }),
    ("VehicleSeat", "SteerFloat", f(-1.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("VehicleSeat", "Throttle", Rule::Int { lo: -1, hi: 1, above: Out::Clamp }),
    ("VehicleSeat", "ThrottleFloat", f(-1.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("VideoDisplay", "VideoTransparency", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("VideoFrame", "RollOffMaxDistance", f(0.0, 3.4028234663852886e+38, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("VideoFrame", "RollOffMinDistance", f(0.0, 3.4028234663852886e+38, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("VideoFrame", "Volume", f(0.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("VideoPlayer", "PlaybackSpeed", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("VideoPlayer", "Volume", f(0.0, 3.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("ViewportFrame", "ImageTransparency", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("WireframeHandleAdornment", "Thickness", f(0.0, f64::INFINITY, Out::Clamp, Out::Clamp, Inf::Keep, Nan::Keep)),
    ("Workspace", "AirDensity", f(0.0, 10.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("Workspace", "AirTurbulenceIntensity", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Workspace", "FallenPartsDestroyHeight", f(-50000.0, 50000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Store)),
    ("Workspace", "Gravity", f(0.0, 1000.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
    ("WrapLayer", "TargetShaping", f(0.0, 1.0, Out::Clamp, Out::Clamp, Inf::Bounds, Nan::Keep)),
];

// Looked up for each class of a lineage on every property write: foldhash, not SipHash.
type Fast<K, V> = HashMap<K, V, foldhash::fast::FixedState>;

fn rules() -> &'static Fast<(&'static str, &'static str), Rule> {
    static RULES: OnceLock<Fast<(&'static str, &'static str), Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let mut map = Fast::with_capacity_and_hasher(MEASURED.len() + SPECIAL.len(), Default::default());
        for &(class, key, rule) in MEASURED.iter().chain(SPECIAL) {
            map.insert((class, key), rule);
        }
        map
    })
}

/// The property names `rows` mention, so a write of any other name (most of them)
/// costs one lookup instead of one per class of its lineage.
fn names_of<'a, T>(rows: impl Iterator<Item = &'a (&'static str, &'static str, T)>) -> std::collections::HashSet<&'static str, foldhash::fast::FixedState>
where
    T: 'a,
{
    rows.map(|&(_, key, _)| key).collect()
}

/// The rule `class.key` follows: its own row or its nearest superclass's.
pub(crate) fn rule(class: &str, key: &str) -> Option<Rule> {
    static NAMES: OnceLock<std::collections::HashSet<&'static str, foldhash::fast::FixedState>> = OnceLock::new();
    if !NAMES.get_or_init(|| names_of(MEASURED.iter().chain(SPECIAL))).contains(key) {
        return None;
    }
    let rules = rules();
    super::world::class_chain(class)
        .iter()
        .find_map(|ancestor| rules.get(&(ancestor.as_str(), key)).copied())
}

/// `Lighting.ClockTime = hours` as the real 0.751 client stores it (23 Dec 2026): the
/// hours become a float32, outside 0..24 they are 0, and the time keeps the whole
/// seconds of that float32 times 3600 (multiplied as a float32). It reads back as a
/// float32 of those seconds. 23.99999 reads 23.999721527099609, 0.0024999999441206455
/// (9 s) reads itself, 23.9999999 (24 as a float32) reads 0, and of every 13th second
/// of the day, read and written back, 268 come back one second earlier (117 s reads
/// 116 s), as there.
pub(crate) fn clock_time(number: f64) -> f64 {
    let hours = number as f32;
    if !(0.0..24.0).contains(&hours) {
        return 0.0;
    }
    let seconds = (hours * 3600.0).floor();
    (seconds / 3600.0) as f64
}

/// A number's conversion to the property's declared type.
pub(crate) fn convert(expected: &str, number: f64) -> f64 {
    match expected {
        "float" => number as f32 as f64,
        "int" => number as i32 as f64,
        "int64" => number.round() as i64 as f64,
        _ => number,
    }
}

fn message(text: &str, class: &str, key: &str) -> String {
    text.replace("%C", class).replace("%P", key)
}

/// What writing `number` to `class.key` (declared `expected`) does. `read` gives
/// another property's current value, for rules bounded by one.
#[cfg(test)]
thread_local! {
    static UNBOUNDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// For test worlds that drive Rove with values or modes no script can set on a real
/// client (Gravity 3600, zero-length rods, an orthographic Camera): numbers keep only
/// their type's conversion, data types only the old part-size floor, and no write is
/// dropped or rewritten. `write_rules_tests` covers the rules themselves.
#[cfg(test)]
pub(crate) fn off_for_tests() {
    UNBOUNDED.with(|flag| flag.set(true));
}

/// Back on, for a test in such a world that checks a script-write rule.
#[cfg(test)]
pub(crate) fn on_for_tests() {
    UNBOUNDED.with(|flag| flag.set(false));
}

fn unbounded() -> bool {
    #[cfg(test)]
    return UNBOUNDED.with(|flag| flag.get());
    #[cfg(not(test))]
    false
}

pub(crate) fn apply(
    class: &str,
    key: &str,
    expected: &str,
    number: f64,
    read: &mut dyn FnMut(&str) -> Option<Json>,
) -> Outcome {
    match rule(class, key) {
        Some(rule) if !unbounded() => apply_rule(rule, class, key, expected, number, read),
        _ => Outcome::Store(convert(expected, number)),
    }
}

pub(crate) fn apply_rule(
    rule: Rule,
    class: &str,
    key: &str,
    expected: &str,
    number: f64,
    read: &mut dyn FnMut(&str) -> Option<Json>,
) -> Outcome {
    let converted = convert(expected, number);
    match rule {
        Rule::Ignore => Outcome::Keep,
        Rule::Float { lo, hi, below, above, inf, nan } => {
            if number.is_nan() {
                return match nan {
                    Nan::Store => Outcome::Store(f64::NAN),
                    Nan::Lo => Outcome::Store(lo),
                    Nan::Keep => Outcome::Keep,
                };
            }
            if converted.is_infinite() && inf == Inf::Keep {
                return Outcome::Keep;
            }
            if converted < lo {
                return match below {
                    Out::Clamp => Outcome::Store(lo),
                    Out::Keep => Outcome::Keep,
                };
            }
            if converted > hi {
                return match above {
                    Out::Clamp => Outcome::Store(hi),
                    Out::Keep => Outcome::Keep,
                };
            }
            Outcome::Store(converted)
        }
        Rule::Int { lo, hi, above } => {
            let value = converted as i64;
            if value < lo {
                Outcome::Store(lo as f64)
            } else if value > hi {
                match above {
                    Out::Clamp => Outcome::Store(hi as f64),
                    Out::Keep => Outcome::Keep,
                }
            } else {
                Outcome::Store(converted)
            }
        }
        Rule::WholeClamped { lo, hi } => {
            let value = number as f32 as f64;
            let bounded = if value < lo {
                lo
            } else if value > hi {
                hi
            } else {
                value
            };
            Outcome::Store(bounded as i32 as f64)
        }
        Rule::IntClamped { lo, hi } => Outcome::Store(((number as f32 as i32) as i64).clamp(lo, hi) as f64),
        Rule::NonNegative(text) => {
            if converted < 0.0 {
                Outcome::Fail(message(text, class, key))
            } else {
                Outcome::Store(converted)
            }
        }
        Rule::Positive(text) => {
            if converted <= 0.0 {
                Outcome::Fail(message(text, class, key))
            } else {
                Outcome::Store(converted)
            }
        }
        Rule::ClockTime => Outcome::Store(clock_time(number)),
        Rule::UpTo { lo, hi } => {
            if number.is_nan() {
                return Outcome::Store(f64::NAN);
            }
            let hi = read(hi).and_then(|v| v.as_f64()).unwrap_or(f64::INFINITY);
            Outcome::Store(if converted < lo {
                lo
            } else if converted > hi {
                hi.max(lo)
            } else {
                converted
            })
        }
        Rule::AtLeast { lo, hi, floor } => {
            if number.is_nan() {
                return Outcome::Store(f64::NAN);
            }
            let bounded = converted.clamp(lo, hi);
            // A NaN or unreadable floor bounds nothing (`f64::max` keeps the number).
            let floor = read(floor).and_then(|v| v.as_f64()).unwrap_or(f64::NEG_INFINITY);
            Outcome::Store(bounded.max(floor))
        }
        Rule::Cursor => {
            let value = converted as i64;
            if value == -1 {
                return Outcome::Store(-1.0);
            }
            let length = read("Text").and_then(|v| v.as_str().map(str::len)).unwrap_or(0) as i64;
            Outcome::Store(value.clamp(1, length + 1) as f64)
        }
    }
}

// ---------------------------------------------------------------------------------------
// Writes the real client ignores, of any type: the value is checked and converted as
// usual (a wrong type still fails), then dropped. Same sweeps.

static IGNORED: &[(&str, &str)] = &[
    ("Camera", "OrthographicMode"),
    ("Camera", "ProjectionType"),
    ("ChatInputBarConfiguration", "KeyboardKeyCode"),
    ("FormFactorPart", "FormFactor"),
    ("FormFactorPart", "formFactor"),
    ("GuiService", "CoreGuiNavigationEnabled"),
    ("LocalScript", "RunContext"),
    ("PackageLink", "Archivable"),
    ("PackageLink", "archivable"),
    ("ParticleEmitter", "FlipbookIncompatible"),
    ("ScrollingFrame", "SelectionGroup"),
    ("Terrain", "Anchored"),
    ("Terrain", "Archivable"),
    ("Terrain", "archivable"),
    ("Terrain", "BrickColor"),
    ("Terrain", "brickColor"),
    ("Terrain", "CFrame"),
    ("Terrain", "CanCollide"),
    ("Terrain", "Locked"),
    ("Terrain", "Material"),
    ("Terrain", "Orientation"),
    ("Terrain", "Position"),
    ("Terrain", "RotVelocity"),
    ("Terrain", "Rotation"),
    ("Terrain", "Size"),
    ("Terrain", "Velocity"),
    ("TriangleMeshPart", "CollisionFidelity"),
    ("TriangleMeshPart", "FluidFidelity"),
    ("VideoDeviceInput", "Active"),
    ("VideoDeviceInput", "CameraId"),
    ("Workspace", "ModelStreamingMode"),
];

/// Whether the real client ignores script writes to `class.key`.
pub(crate) fn ignored(class: &str, key: &str) -> bool {
    static SET: OnceLock<std::collections::HashSet<(&'static str, &'static str), foldhash::fast::FixedState>> =
        OnceLock::new();
    static NAMES: OnceLock<std::collections::HashSet<&'static str, foldhash::fast::FixedState>> = OnceLock::new();
    if !NAMES.get_or_init(|| IGNORED.iter().map(|&(_, key)| key).collect()).contains(key) {
        return false;
    }
    let set = SET.get_or_init(|| IGNORED.iter().copied().collect());
    super::world::class_chain(class)
        .iter()
        .any(|ancestor| set.contains(&(ancestor.as_str(), key)))
}

// ---------------------------------------------------------------------------------------
// Data-type properties with limits (same sweeps).

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    /// BasePart.Size: each axis within 0.001..=2048.
    PartSize,
    /// TrussPart.Size: the longest axis within 2..=512, the other two 2.
    TrussSize,
    /// BasePart.Color: stored as 8-bit channels (see `pack_color`).
    PartColor,
    /// A Color3 whose channels are clamped to 0..=1.
    UnitColor,
    /// A Vector2 whose components are clamped to 0..=1.
    UnitBox2,
    /// A Vector2 stored normalized; zero gives (1, 0).
    Direction2,
    /// A UDim2 whose negative scales and offsets become 0.
    NonNegativeUDim2,
    /// A Vector3 whose negative components become 0.
    NonNegative3,
    /// A Vector3 stored as written; zero gives this value instead.
    NonZero3([f32; 3]),
    /// A Vector3 stored normalized; zero is ignored.
    Direction3,
    /// A Vector3 stored normalized; zero gives this value instead.
    UnitOr([f32; 3]),
    /// A Vector3 stored as written; zero is ignored.
    NonZeroKeep3,
    /// A Vector3 made perpendicular to another property's direction, then normalized;
    /// zero (or a value along that direction) is ignored.
    Perpendicular3(&'static str),
    /// A NumberRange whose ends are clamped to 0..=1.
    UnitRange,
    /// A NumberSequence whose envelopes become 0.
    NoEnvelope,
    /// A Vector3 whose NaN or infinite components become 0 (a mesh's Scale:
    /// (inf, -inf, 2) reads (0, 0, 2) and (nan, 1, 1) reads (0, 1, 1) on a real
    /// 0.751 client, 24 Dec 2026, probes nan4 and nan6).
    FiniteOrZero3,
}

static SHAPES: &[(&str, &str, Shape)] = &[
    ("BasePart", "Size", Shape::PartSize),
    ("DataModelMesh", "Scale", Shape::FiniteOrZero3),
    ("TrussPart", "Size", Shape::TrussSize),
    ("BasePart", "Color", Shape::PartColor),
    ("CanvasGroup", "GroupColor3", Shape::UnitColor),
    ("Decal", "EmissiveTint", Shape::UnitColor),
    ("MaterialVariant", "EmissiveTint", Shape::UnitColor),
    ("SurfaceAppearance", "EmissiveTint", Shape::UnitColor),
    ("SurfaceAppearance", "Color", Shape::UnitColor),
    ("TerrainDetail", "EmissiveTint", Shape::UnitColor),
    ("GuiObject", "AnchorPoint", Shape::UnitBox2),
    ("UIDragDetector", "DragAxis", Shape::Direction2),
    ("UIDragDetector", "SelectionModeDragSpeed", Shape::NonNegativeUDim2),
    ("AlignPosition", "MaxAxesForce", Shape::NonNegative3),
    ("ViewportFrame", "LightDirection", Shape::NonZero3([-1.0, -1.0, -1.0])),
    ("ControllerManager", "FacingDirection", Shape::NonZeroKeep3),
    ("LinearVelocity", "LineDirection", Shape::Direction3),
    ("Accoutrement", "AttachmentForward", Shape::UnitOr([1.0, 0.0, 0.0])),
    ("Accoutrement", "AttachmentRight", Shape::UnitOr([1.0, 0.0, 0.0])),
    ("Accoutrement", "AttachmentUp", Shape::UnitOr([1.0, 0.0, 0.0])),
    ("Tool", "GripForward", Shape::UnitOr([1.0, 0.0, 0.0])),
    ("Tool", "GripRight", Shape::UnitOr([1.0, 0.0, 0.0])),
    ("Tool", "GripUp", Shape::UnitOr([1.0, 0.0, 0.0])),
    ("Attachment", "Axis", Shape::NonZeroKeep3),
    ("Attachment", "SecondaryAxis", Shape::NonZeroKeep3),
    ("Attachment", "WorldAxis", Shape::NonZeroKeep3),
    ("Attachment", "WorldSecondaryAxis", Shape::NonZeroKeep3),
    ("AlignOrientation", "PrimaryAxis", Shape::NonZeroKeep3),
    ("AlignOrientation", "SecondaryAxis", Shape::Perpendicular3("PrimaryAxis")),
    ("DragDetector", "Axis", Shape::Direction3),
    ("DragDetector", "WorldAxis", Shape::Direction3),
    ("DragDetector", "SecondaryAxis", Shape::Perpendicular3("Axis")),
    ("DragDetector", "WorldSecondaryAxis", Shape::Perpendicular3("WorldAxis")),
    ("LinearVelocity", "PrimaryTangentAxis", Shape::Direction3),
    ("LinearVelocity", "SecondaryTangentAxis", Shape::Perpendicular3("PrimaryTangentAxis")),
    ("InputBinding", "Deadzone", Shape::UnitRange),
    ("Beam", "Transparency", Shape::NoEnvelope),
    ("Trail", "Transparency", Shape::NoEnvelope),
    ("Trail", "WidthScale", Shape::NoEnvelope),
];

fn shape(class: &str, key: &str) -> Option<Shape> {
    static MAP: OnceLock<Fast<(&'static str, &'static str), Shape>> = OnceLock::new();
    static NAMES: OnceLock<std::collections::HashSet<&'static str, foldhash::fast::FixedState>> = OnceLock::new();
    if !NAMES.get_or_init(|| names_of(SHAPES.iter())).contains(key) {
        return None;
    }
    let map = MAP.get_or_init(|| SHAPES.iter().map(|&(c, k, s)| ((c, k), s)).collect());
    super::world::class_chain(class)
        .iter()
        .find_map(|ancestor| map.get(&(ancestor.as_str(), key)).copied())
}

/// The real client's 8-bit color: each channel times 255, truncated to an int (NaN is
/// 0), packed as `r | g << 8 | b << 16` in one 32-bit int and read back a byte at a
/// time, so out-of-range channels spill into their neighbours. Color3.new(1.5, -0.5,
/// 0.25) reads back (126, 129, 255) / 255; Color3.new(0.25, 0.5, 0.75) reads
/// (63, 127, 191) / 255.
pub(crate) fn pack_color(r: f32, g: f32, b: f32) -> [f32; 3] {
    let channel = |c: f32| (c * 255.0) as i32 as u32;
    let packed = channel(r) | channel(g).wrapping_shl(8) | channel(b).wrapping_shl(16);
    [0, 8, 16].map(|shift| ((packed >> shift) & 0xff) as f32 / 255.0)
}

/// `v` scaled to length 1 the way the real client does it, in float32 with a
/// reciprocal (Vector3.new(1e6, 2e-7, -4096.5) gives Y 1.99998316e-13). None for zero
/// or non-finite lengths.
pub(crate) fn normalized<const N: usize>(v: [f32; N]) -> Option<[f32; N]> {
    let length = v.iter().fold(0.0f32, |sum, c| sum + c * c).sqrt();
    if !(length.is_finite() && length > 0.0) {
        return None;
    }
    let inverse = 1.0 / length;
    Some(v.map(|c| c * inverse))
}

fn vector3(value: &mlua::Value) -> Option<[f32; 3]> {
    match value {
        mlua::Value::Vector(v) => Some([v.x(), v.y(), v.z()]),
        _ => None,
    }
}

fn make_vector3(v: [f32; 3]) -> mlua::Value {
    mlua::Value::Vector(mlua::Vector::new(v[0], v[1], v[2]))
}

/// A data-type value as the real client stores it for `class.key`; None when it
/// ignores the write. `read` gives another property's current value.
pub(crate) fn data_type(
    lua: &mlua::Lua,
    class: &str,
    key: &str,
    value: mlua::Value,
    read: &mut dyn FnMut(&str) -> Option<mlua::Value>,
) -> mlua::Result<Option<mlua::Value>> {
    use super::numeric::{Color3, Vector2};
    let Some(shape) = shape(class, key) else {
        return Ok(Some(value));
    };
    // A part keeps its size when one axis of the new one is NaN or infinite
    // (real 0.751 client, 24 Dec 2026, probe nan4: (nan, 1, 1) and
    // (1, -inf, 1) leave 3, 4, 5 as it was).
    if matches!(shape, Shape::PartSize | Shape::TrussSize)
        && vector3(&value).is_some_and(|v| v.iter().any(|c| !c.is_finite()))
    {
        return Ok(None);
    }
    if unbounded() {
        let floor = |c: f32| if c < 0.001 { 0.001 } else { c };
        return Ok(Some(match (shape, vector3(&value)) {
            (Shape::PartSize | Shape::TrussSize, Some(v)) => make_vector3(v.map(floor)),
            _ => value,
        }));
    }
    let stored = match shape {
        Shape::PartSize | Shape::TrussSize => {
            let Some(v) = vector3(&value) else { return Ok(Some(value)) };
            let axis = |c: f32| if c < 0.001 { 0.001 } else if c > 2048.0 { 2048.0 } else { c };
            let v = v.map(axis);
            if shape == Shape::TrussSize {
                let longest = (0..3).fold(0, |best, i| if v[i] > v[best] { i } else { best });
                let mut truss = [2.0f32; 3];
                truss[longest] = v[longest].clamp(2.0, 512.0);
                make_vector3(truss)
            } else {
                make_vector3(v)
            }
        }
        Shape::PartColor | Shape::UnitColor => {
            let mlua::Value::UserData(object) = &value else { return Ok(Some(value)) };
            let Ok(color) = object.borrow::<Color3>().map(|c| *c) else { return Ok(Some(value)) };
            let [r, g, b] = [color.r as f32, color.g as f32, color.b as f32];
            let [r, g, b] = if shape == Shape::PartColor {
                pack_color(r, g, b)
            } else {
                [r, g, b].map(|c| c.clamp(0.0, 1.0))
            };
            mlua::Value::UserData(lua.create_userdata(Color3 { r: r as f64, g: g as f64, b: b as f64 })?)
        }
        Shape::UnitBox2 | Shape::Direction2 => {
            let mlua::Value::UserData(object) = &value else { return Ok(Some(value)) };
            let Ok(v) = object.borrow::<Vector2>().map(|v| *v) else { return Ok(Some(value)) };
            let [x, y] = if shape == Shape::UnitBox2 {
                [v.x as f32, v.y as f32].map(|c| c.clamp(0.0, 1.0))
            } else {
                normalized([v.x as f32, v.y as f32]).unwrap_or([1.0, 0.0])
            };
            mlua::Value::UserData(lua.create_userdata(Vector2::new(x as f64, y as f64))?)
        }
        Shape::NonNegative3 => {
            let Some(v) = vector3(&value) else { return Ok(Some(value)) };
            make_vector3(v.map(|c| if c < 0.0 { 0.0 } else { c }))
        }
        Shape::FiniteOrZero3 => {
            let Some(v) = vector3(&value) else { return Ok(Some(value)) };
            make_vector3(v.map(|c| if c.is_finite() { c } else { 0.0 }))
        }
        Shape::NonZero3(fallback) => {
            let Some(v) = vector3(&value) else { return Ok(Some(value)) };
            if v == [0.0; 3] { make_vector3(fallback) } else { value }
        }
        Shape::NonZeroKeep3 => {
            let Some(v) = vector3(&value) else { return Ok(Some(value)) };
            if v == [0.0; 3] {
                return Ok(None);
            }
            value
        }
        Shape::Direction3 => {
            let Some(v) = vector3(&value) else { return Ok(Some(value)) };
            match normalized(v) {
                Some(unit) => make_vector3(unit),
                None if v == [0.0; 3] => return Ok(None),
                None => value,
            }
        }
        Shape::UnitOr(fallback) => {
            let Some(v) = vector3(&value) else { return Ok(Some(value)) };
            match normalized(v) {
                Some(unit) => make_vector3(unit),
                None if v == [0.0; 3] => make_vector3(fallback),
                None => value,
            }
        }
        Shape::Perpendicular3(other) => {
            let Some(v) = vector3(&value) else { return Ok(Some(value)) };
            let axis = read(other).as_ref().and_then(vector3).and_then(normalized).unwrap_or([1.0, 0.0, 0.0]);
            let along = v[0] * axis[0] + v[1] * axis[1] + v[2] * axis[2];
            let rest = [0, 1, 2].map(|i| v[i] - along * axis[i]);
            match normalized(rest) {
                Some(unit) => make_vector3(unit),
                None if v == [0.0; 3] => return Ok(None),
                // Along the other axis, or not finite: the setter decides.
                None => value,
            }
        }
        Shape::UnitRange | Shape::NoEnvelope | Shape::NonNegativeUDim2 => {
            let mut json = super::values::to_json(lua, &value)?;
            let unit = |n: &mut Json| {
                if let Some(x) = n.as_f64() {
                    *n = Json::from(x.clamp(0.0, 1.0));
                }
            };
            match shape {
                Shape::UnitRange => {
                    if let Some(ends) = json.get_mut("$number_range").and_then(Json::as_array_mut) {
                        ends.iter_mut().for_each(unit);
                    }
                }
                Shape::NoEnvelope => {
                    if let Some(points) = json.get_mut("$number_sequence").and_then(Json::as_array_mut) {
                        for point in points {
                            if let Some(envelope) = point
                                .get_mut("$number_keypoint")
                                .and_then(Json::as_array_mut)
                                .and_then(|p| p.get_mut(2))
                            {
                                *envelope = Json::from(0.0);
                            }
                        }
                    }
                }
                _ => {
                    if let Some(axes) = json.get_mut("$udim2").and_then(Json::as_array_mut) {
                        for axis in axes {
                            let parts = axis.get_mut("$udim").and_then(Json::as_array_mut);
                            for part in parts.into_iter().flatten() {
                                if part.as_f64().is_some_and(|n| n < 0.0) {
                                    *part = Json::from(0);
                                }
                            }
                        }
                    }
                }
            }
            super::values::from_json(lua, &json)?
        }
    };
    Ok(Some(stored))
}

// ---------------------------------------------------------------------------------------
// Rules on a converted value of any other type (same sweeps).

/// Enum items a property ignores (the write leaves the old item).
static IGNORED_ITEMS: &[(&str, &str, &str, i64)] = &[
    // PartOperation.RenderFidelity = Performance keeps Automatic or Precise.
    ("PartOperation", "RenderFidelity", "RenderFidelity", 2),
];

/// The rigid accessory id lists of a HumanoidDescription.
static ACCESSORY_LISTS: &[&str] = &[
    "BackAccessory", "FaceAccessory", "FrontAccessory", "HairAccessory", "HatAccessory",
    "NeckAccessory", "ShouldersAccessory", "WaistAccessory",
];

/// Services whose Sandboxed a script cannot change, whatever the value.
static FIXED_SANDBOX: &[&str] = &[
    "CSGDictionaryService", "FlyweightService", "HeightmapImporterService",
    "MemoryStoreService", "NonReplicatedCSGDictionaryService", "ProximityPromptService",
    "TestService", "VirtualInputManager",
];

fn is_a(class: &str, base: &str) -> bool {
    super::world::class_chain(class).iter().any(|ancestor| ancestor == base)
}

/// A converted value as the real client stores it for `class.key`, for the rules
/// that are not about numbers or data types; None when it ignores the write.
/// `raw_key` is the member as the script wrote it.
pub(crate) fn finish(
    lua: &mlua::Lua,
    class: &str,
    raw_key: &str,
    key: &str,
    value: mlua::Value,
) -> mlua::Result<Option<mlua::Value>> {
    if unbounded() {
        return Ok(Some(value));
    }
    if ignored(class, key) {
        return Ok(None);
    }
    if key == "Sandboxed" && FIXED_SANDBOX.contains(&class) {
        return Err(mlua::Error::RuntimeError(format!("{raw_key} cannot be changed on a {class}")));
    }
    if let mlua::Value::UserData(_) = &value {
        let ignored_item = IGNORED_ITEMS.iter().any(|&(base, member, kind, number)| {
            member == key
                && is_a(class, base)
                && super::values::to_json(lua, &value).ok().is_some_and(|json| {
                    json.pointer("/$enum/type").and_then(Json::as_str) == Some(kind)
                        && json.pointer("/$enum/value").and_then(Json::as_i64) == Some(number)
                })
        });
        return Ok((!ignored_item).then_some(value));
    }
    let mlua::Value::String(text) = &value else {
        return Ok(Some(value));
    };
    let Some(stored) = string(class, key, &text.to_string_lossy()) else {
        return Ok(Some(value));
    };
    Ok(stored.map(|text| lua.create_string(text)).transpose()?.map(mlua::Value::String))
}

/// A string write's rule: None to store it as written, Some(None) to ignore it.
pub(crate) fn string(class: &str, key: &str, text: &str) -> Option<Option<String>> {
    // BasePart.CollisionGroup = "" keeps the group.
    if key == "CollisionGroup" && text.is_empty() && is_a(class, "BasePart") {
        return Some(None);
    }
    // A HumanoidDescription's accessory list keeps only its positive ids, each read as
    // `strtoll` reads it (the leading whole number, saturating): "12, 34" reads
    // "12,34", "12,abc" "12", "1,,2" "1,2", "+4" "4", "007" "7", "1.5" "1", "12 34"
    // "12", "99999999999999999999" "9223372036854775807", and "-3", "0x10" and "RoveWR"
    // "" (real 0.751 client, 23 Dec 2026).
    if ACCESSORY_LISTS.contains(&key) && is_a(class, "HumanoidDescription") {
        let ids: Vec<String> = text
            .split(',')
            .map(leading_int64)
            .filter(|&id| id > 0)
            .map(|id| id.to_string())
            .collect();
        let ids = ids.join(",");
        return (ids != text).then_some(Some(ids));
    }
    // Locale ids are stored lowercased ("RoveWR" reads "rovewr").
    if matches!(key, "SourceLocaleId" | "DevelopmentLanguage") && is_a(class, "LocalizationTable") {
        let lower = text.to_ascii_lowercase();
        return (lower != text).then_some(Some(lower));
    }
    // A Decal's or Texture's maps take a roblox.com asset URL as rbxassetid.
    if matches!(key, "ColorMap" | "MetalnessMap" | "NormalMap" | "RoughnessMap" | "Texture")
        && is_a(class, "FaceInstance")
    {
        let id = asset_url_id(text)?;
        return Some(Some(format!("rbxassetid://{id}")));
    }
    None
}

/// The asset id a real 0.751 client finds in a URL written to a Decal's texture (23 Dec
/// 2026): only for an "http://" or "https://" URL (that case), whatever its host and
/// path, the text after its first "id=" (any case, also inside "assetversionid=") up to
/// the next '&'. "http://www.roblox.com/asset/?id=54321", "...asset?id=7",
/// "https://assetdelivery.roblox.com/v1/asset/?id=5", "...asset/?ID=5",
/// "...?version=1&id=5", "...asset/?assetversionid=5", "http://evilroblox.com/asset/?id=5",
/// "http://www.roblox.com/library/?id=5" and "...?id=123&x=1" give 54321, 7, 5, 5, 5, 5,
/// 5, 5 and 123, "...?id=12x" 12x and "...?id=5#x" 5#x; "...?id=" and "...?id=&id=6"
/// (an empty first id), "HTTP://WWW.ROBLOX.COM/asset/?id=5", "Http://..." and
/// "www.roblox.com/asset/?id=5" none.
fn asset_url_id(text: &str) -> Option<&str> {
    if !text.starts_with("http://") && !text.starts_with("https://") {
        return None;
    }
    let at = text.to_ascii_lowercase().find("id=")? + "id=".len();
    let id = text[at..].split('&').next().unwrap_or_default();
    (!id.is_empty()).then_some(id)
}

/// `strtoll(text, NULL, 10)`: leading C whitespace, a sign, then the digits up to the
/// first other character; no digits is 0 and out-of-range values saturate.
fn leading_int64(text: &str) -> i64 {
    let text = text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let mut value: i64 = 0;
    for digit in digits.bytes().take_while(u8::is_ascii_digit).map(|b| i64::from(b - b'0')) {
        let next = value.checked_mul(10).and_then(|v| if negative { v.checked_sub(digit) } else { v.checked_add(digit) });
        match next {
            Some(next) => value = next,
            None => return if negative { i64::MIN } else { i64::MAX },
        }
    }
    value
}
