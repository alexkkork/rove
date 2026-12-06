// Hover text and parameter hints for Luau's standard library and Roblox's
// globals and datatype constructors. One entry per line:
//   name | signature | one-line description
// Executor functions live in executor-docs.json (generated from the rove.wtf
// reference); Roblox class members come from api-data.json.

const TABLE = `
print|print(...: any)|Writes its arguments to the output, separated by spaces.
warn|warn(...: any)|Writes its arguments to the output as a warning.
error|error(message: any, level: number?)|Raises an error. level 1 (default) blames the caller's line, 2 its caller, 0 adds no position.
assert|assert(value: T, message: string?) -> T|Raises message (default "assertion failed!") when value is false or nil; otherwise returns its arguments.
pcall|pcall(f: function, ...: any) -> (boolean, ...any)|Calls f in protected mode: returns true and its results, or false and the error.
xpcall|xpcall(f: function, handler: (err: any) -> any, ...: any) -> (boolean, ...any)|Like pcall, but on error calls handler with the error (with the stack still intact) and returns its result.
select|select(index: number | "#", ...: any) -> ...any|The arguments after position index, or with "#" their count.
type|type(value: any) -> string|The basic Luau type: nil, boolean, number, string, table, function, thread, userdata, vector or buffer.
typeof|typeof(value: any) -> string|Like type, but names Roblox types too (Instance, Vector3, CFrame, EnumItem …).
tostring|tostring(value: any) -> string|Converts a value to a string, using __tostring when set.
tonumber|tonumber(value: any, base: number?) -> number?|Converts a string (in base 2–36, default 10) to a number, or nil if it isn't one.
pairs|pairs(t: table) -> (function, table, nil)|Iterates every key and value of a table. A plain for k, v in t do works the same.
ipairs|ipairs(t: table) -> (function, table, number)|Iterates t[1], t[2] … until the first nil.
next|next(t: table, key: any?) -> (any, any)|The key and value after key in t (the first pair when key is nil).
rawget|rawget(t: table, key: any) -> any|Reads t[key] without __index.
rawset|rawset(t: table, key: any, value: any) -> table|Writes t[key] = value without __newindex.
rawequal|rawequal(a: any, b: any) -> boolean|Compares without __eq.
rawlen|rawlen(t: table | string) -> number|Length without __len.
setmetatable|setmetatable(t: table, mt: table?) -> table|Sets t's metatable and returns t. Errors if the current one has __metatable.
getmetatable|getmetatable(value: any) -> table?|The value's metatable, or its __metatable field when set.
require|require(module: ModuleScript) -> any|Runs a ModuleScript once and returns what it returns; later calls return the same value.
unpack|unpack(t: table, i: number?, j: number?) -> ...any|Returns t[i] … t[j] (default 1 to #t). Same as table.unpack.
newproxy|newproxy(addMetatable: boolean?) -> userdata|A blank userdata, optionally with an empty metatable of its own.
collectgarbage|collectgarbage(option: "count") -> number|With "count", the Luau heap size in KB.
gcinfo|gcinfo() -> number|The Luau heap size in KB.
getfenv|getfenv(target: function | number?) -> table|The environment of a function or stack level (deprecated: disables some optimisations).
setfenv|setfenv(target: function | number, env: table)|Sets the environment of a function or stack level (deprecated: disables some optimisations).
loadstring|loadstring(source: string, chunkname: string?) -> (function?, string?)|Compiles Luau source into a function, or returns nil and the error.
tick|tick() -> number|Seconds since the Unix epoch, in local time. Prefer os.clock or DateTime.
time|time() -> number|Seconds since the game started running.
elapsedTime|elapsedTime() -> number|Seconds since the Roblox client started.
wait|wait(seconds: number?) -> (number, number)|Deprecated: yields at least seconds (throttled). Use task.wait.
spawn|spawn(f: function)|Deprecated: runs f on the next throttled resume. Use task.spawn or task.defer.
delay|delay(seconds: number, f: function)|Deprecated: runs f after seconds. Use task.delay.
version|version() -> string|The Roblox client version.
settings|settings() -> GlobalSettings|The global settings object.
UserSettings|UserSettings() -> UserSettings|The local user's settings object.
printidentity|printidentity(prefix: string?)|Prints the current thread's security identity.
game|game: DataModel|The root of the game: every service and the world.
workspace|workspace: Workspace|The 3D world (game.Workspace).
script|script: LuaSourceContainer|The script this code runs in (nil-like in the executor).
shared|shared: table|A table shared by every script in the same VM.
_G|_G: table|The global table shared by scripts in the same VM.
Enum|Enum: Enums|Every Roblox enum, as Enum.Name.Item.

task.wait|task.wait(seconds: number?) -> number|Yields until the next Heartbeat after seconds (default: next frame); returns the time waited.
task.spawn|task.spawn(f: function | thread, ...: any) -> thread|Runs f (or resumes a thread) right away with the arguments, until it yields.
task.defer|task.defer(f: function | thread, ...: any) -> thread|Runs f at the end of the current resumption cycle instead of right away.
task.delay|task.delay(seconds: number, f: function | thread, ...: any) -> thread|Runs f after seconds, on a Heartbeat.
task.cancel|task.cancel(thread: thread)|Stops a thread scheduled with task.spawn/defer/delay or a yielded one.
task.desynchronize|task.desynchronize()|Moves the current thread to parallel execution (inside an Actor).
task.synchronize|task.synchronize()|Moves the current thread back to serial execution.

string.byte|string.byte(s: string, i: number?, j: number?) -> ...number|The byte values of s[i] … s[j] (default i = 1, j = i).
string.char|string.char(...: number) -> string|A string made of the given byte values.
string.find|string.find(s: string, pattern: string, init: number?, plain: boolean?) -> (number?, number?, ...string)|The start and end of the first match of pattern (plain text when plain is true), plus any captures.
string.format|string.format(format: string, ...: any) -> string|Formats values like C's printf: %d %i %s %q %f %g %x %X %o %c %e %%.
string.gmatch|string.gmatch(s: string, pattern: string) -> () -> ...string|An iterator over every match of pattern in s.
string.gsub|string.gsub(s: string, pattern: string, repl: string | table | function, n: number?) -> (string, number)|Replaces matches of pattern (up to n) and returns the result and the count.
string.len|string.len(s: string) -> number|The length in bytes (same as #s).
string.lower|string.lower(s: string) -> string|Lowercase copy.
string.upper|string.upper(s: string) -> string|Uppercase copy.
string.match|string.match(s: string, pattern: string, init: number?) -> ...string?|The captures (or whole match) of the first match of pattern.
string.rep|string.rep(s: string, n: number, sep: string?) -> string|s repeated n times.
string.reverse|string.reverse(s: string) -> string|s backwards (bytes).
string.sub|string.sub(s: string, i: number, j: number?) -> string|The substring from i to j (negative counts from the end).
string.split|string.split(s: string, separator: string?) -> {string}|Splits s on separator (default ","), keeping empty parts.
string.pack|string.pack(format: string, ...: any) -> string|Packs values into a binary string.
string.unpack|string.unpack(format: string, s: string, init: number?) -> ...any|Reads values packed with string.pack.
string.packsize|string.packsize(format: string) -> number|The size of a string.pack result for a fixed-size format.

table.insert|table.insert(t: {T}, value: T) / table.insert(t, pos: number, value)|Appends value, or inserts it at pos and shifts the rest up.
table.remove|table.remove(t: {T}, pos: number?) -> T?|Removes and returns t[pos] (default the last element), shifting the rest down.
table.find|table.find(t: {T}, value: T, init: number?) -> number?|The first index of value in the array part, or nil.
table.concat|table.concat(t: {string | number}, sep: string?, i: number?, j: number?) -> string|Joins array elements with sep.
table.sort|table.sort(t: {T}, comp: ((a: T, b: T) -> boolean)?)|Sorts the array in place (not stable).
table.clear|table.clear(t: table)|Removes every key but keeps the allocated space.
table.clone|table.clone(t: T) -> T|A shallow copy (same metatable, not frozen).
table.create|table.create(count: number, value: T?) -> {T}|An array of count elements, all value, with space preallocated.
table.freeze|table.freeze(t: T) -> T|Makes t read-only (shallow) and returns it.
table.isfrozen|table.isfrozen(t: table) -> boolean|Whether t is frozen.
table.move|table.move(a: table, f: number, e: number, t: number, a2: table?) -> table|Copies a[f..e] into a2 (default a) starting at t.
table.pack|table.pack(...: any) -> { n: number, ...any }|The arguments as a table with n set to their count.
table.unpack|table.unpack(t: table, i: number?, j: number?) -> ...any|Returns t[i] … t[j] (default 1 to #t).
table.maxn|table.maxn(t: table) -> number|The largest positive numeric key.
table.foreach|table.foreach(t: table, f: (key, value) -> any)|Deprecated: calls f for every pair. Use a for loop.
table.foreachi|table.foreachi(t: table, f: (index, value) -> any)|Deprecated: calls f for every array element. Use a for loop.
table.getn|table.getn(t: table) -> number|Deprecated: same as #t.

math.abs|math.abs(x: number) -> number|Absolute value.
math.ceil|math.ceil(x: number) -> number|Rounds up to an integer.
math.floor|math.floor(x: number) -> number|Rounds down to an integer.
math.round|math.round(x: number) -> number|Rounds to the nearest integer, halves away from zero.
math.clamp|math.clamp(x: number, min: number, max: number) -> number|x limited to [min, max].
math.min|math.min(x: number, ...: number) -> number|The smallest argument.
math.max|math.max(x: number, ...: number) -> number|The largest argument.
math.sqrt|math.sqrt(x: number) -> number|Square root.
math.pow|math.pow(x: number, y: number) -> number|x to the power y (same as x ^ y).
math.exp|math.exp(x: number) -> number|e to the power x.
math.log|math.log(x: number, base: number?) -> number|Logarithm (natural by default).
math.log10|math.log10(x: number) -> number|Base-10 logarithm.
math.sin|math.sin(x: number) -> number|Sine (radians).
math.cos|math.cos(x: number) -> number|Cosine (radians).
math.tan|math.tan(x: number) -> number|Tangent (radians).
math.asin|math.asin(x: number) -> number|Arc sine, in radians.
math.acos|math.acos(x: number) -> number|Arc cosine, in radians.
math.atan|math.atan(x: number) -> number|Arc tangent, in radians.
math.atan2|math.atan2(y: number, x: number) -> number|The angle of (x, y) in radians, using both signs.
math.sinh|math.sinh(x: number) -> number|Hyperbolic sine.
math.cosh|math.cosh(x: number) -> number|Hyperbolic cosine.
math.tanh|math.tanh(x: number) -> number|Hyperbolic tangent.
math.deg|math.deg(x: number) -> number|Radians to degrees.
math.rad|math.rad(x: number) -> number|Degrees to radians.
math.fmod|math.fmod(x: number, y: number) -> number|Remainder of x / y, rounding the quotient toward zero.
math.modf|math.modf(x: number) -> (number, number)|The integer and fractional parts of x.
math.frexp|math.frexp(x: number) -> (number, number)|m and e with x = m * 2^e.
math.ldexp|math.ldexp(m: number, e: number) -> number|m * 2^e.
math.sign|math.sign(x: number) -> number|-1, 0 or 1.
math.noise|math.noise(x: number, y: number?, z: number?) -> number|Perlin noise, roughly in [-1, 1].
math.random|math.random(m: number?, n: number?) -> number|A random number in [0, 1), or an integer in [1, m] or [m, n].
math.randomseed|math.randomseed(seed: number)|Seeds math.random.
math.lerp|math.lerp(a: number, b: number, t: number) -> number|a + (b - a) * t, exact at t = 1.
math.map|math.map(x: number, inMin: number, inMax: number, outMin: number, outMax: number) -> number|Maps x from one range onto another.
math.isnan|math.isnan(x: number) -> boolean|Whether x is NaN.
math.isinf|math.isinf(x: number) -> boolean|Whether x is ±infinity.
math.isfinite|math.isfinite(x: number) -> boolean|Whether x is neither NaN nor infinite.
math.pi|math.pi: number|π.
math.huge|math.huge: number|Infinity.

coroutine.create|coroutine.create(f: function) -> thread|A new coroutine that runs f.
coroutine.resume|coroutine.resume(co: thread, ...: any) -> (boolean, ...any)|Starts or continues co; returns true and what it yielded or returned, or false and the error.
coroutine.yield|coroutine.yield(...: any) -> ...any|Suspends the running coroutine, passing values to resume.
coroutine.wrap|coroutine.wrap(f: function) -> (...any) -> ...any|A function that resumes a new coroutine each call and raises its errors.
coroutine.status|coroutine.status(co: thread) -> string|"running", "suspended", "normal" or "dead".
coroutine.running|coroutine.running() -> thread|The running coroutine.
coroutine.isyieldable|coroutine.isyieldable() -> boolean|Whether the running code can yield.
coroutine.close|coroutine.close(co: thread) -> (boolean, any?)|Closes a suspended or dead coroutine.

os.time|os.time(t: table?) -> number|Unix time in seconds, or the time of a date table.
os.clock|os.clock() -> number|High-resolution CPU time in seconds, for measuring durations.
os.date|os.date(format: string?, time: number?) -> string | table|Formats a time ("*t" or "!*t" gives a table).
os.difftime|os.difftime(t2: number, t1: number) -> number|t2 - t1 in seconds.

bit32.band|bit32.band(...: number) -> number|Bitwise AND.
bit32.bor|bit32.bor(...: number) -> number|Bitwise OR.
bit32.bxor|bit32.bxor(...: number) -> number|Bitwise XOR.
bit32.bnot|bit32.bnot(x: number) -> number|Bitwise NOT.
bit32.btest|bit32.btest(...: number) -> boolean|Whether the AND of the arguments is non-zero.
bit32.lshift|bit32.lshift(x: number, n: number) -> number|Shifts left by n bits.
bit32.rshift|bit32.rshift(x: number, n: number) -> number|Logical right shift by n bits.
bit32.arshift|bit32.arshift(x: number, n: number) -> number|Arithmetic right shift by n bits.
bit32.lrotate|bit32.lrotate(x: number, n: number) -> number|Rotates left by n bits.
bit32.rrotate|bit32.rrotate(x: number, n: number) -> number|Rotates right by n bits.
bit32.extract|bit32.extract(x: number, field: number, width: number?) -> number|Bits field … field + width - 1 of x.
bit32.replace|bit32.replace(x: number, v: number, field: number, width: number?) -> number|x with bits field … field + width - 1 replaced by v.
bit32.countlz|bit32.countlz(x: number) -> number|Leading zero bits.
bit32.countrz|bit32.countrz(x: number) -> number|Trailing zero bits.
bit32.byteswap|bit32.byteswap(x: number) -> number|Reverses the byte order.

utf8.char|utf8.char(...: number) -> string|A UTF-8 string from codepoints.
utf8.codepoint|utf8.codepoint(s: string, i: number?, j: number?) -> ...number|The codepoints between byte positions i and j.
utf8.codes|utf8.codes(s: string)|Iterates (byte position, codepoint) over s.
utf8.len|utf8.len(s: string, i: number?, j: number?) -> number?|The number of codepoints, or nil and the position of the first invalid byte.
utf8.offset|utf8.offset(s: string, n: number, i: number?) -> number?|The byte position of the n-th codepoint.
utf8.charpattern|utf8.charpattern: string|A pattern matching one UTF-8 character.

buffer.create|buffer.create(size: number) -> buffer|A zero-filled buffer of size bytes.
buffer.fromstring|buffer.fromstring(s: string) -> buffer|A buffer holding a copy of s.
buffer.tostring|buffer.tostring(b: buffer) -> string|The buffer's bytes as a string.
buffer.len|buffer.len(b: buffer) -> number|Size in bytes.
buffer.copy|buffer.copy(target: buffer, targetOffset: number, source: buffer, sourceOffset: number?, count: number?)|Copies bytes between buffers.
buffer.fill|buffer.fill(b: buffer, offset: number, value: number, count: number?)|Sets count bytes to value.
buffer.readstring|buffer.readstring(b: buffer, offset: number, count: number) -> string|Reads count bytes as a string.
buffer.writestring|buffer.writestring(b: buffer, offset: number, value: string, count: number?)|Writes a string's bytes.

debug.traceback|debug.traceback(message: string?, level: number?) -> string|A readable stack trace.
debug.info|debug.info(target: function | number, options: string) -> ...any|Facts about a function or stack level: s source, l line, n name, a arity, f function.
debug.profilebegin|debug.profilebegin(label: string)|Opens a MicroProfiler label.
debug.profileend|debug.profileend()|Closes the last MicroProfiler label.

vector.create|vector.create(x: number, y: number, z: number) -> vector|A native 3-component vector.
vector.magnitude|vector.magnitude(v: vector) -> number|Length.
vector.normalize|vector.normalize(v: vector) -> vector|Unit vector in the same direction.
vector.dot|vector.dot(a: vector, b: vector) -> number|Dot product.
vector.cross|vector.cross(a: vector, b: vector) -> vector|Cross product.

Instance.new|Instance.new(className: string, parent: Instance?) -> Instance|Creates an instance of a class. Set its properties before parenting it.
Vector3.new|Vector3.new(x: number?, y: number?, z: number?) -> Vector3|A 3D vector (missing components are 0).
Vector3.zero|Vector3.zero: Vector3|(0, 0, 0).
Vector3.one|Vector3.one: Vector3|(1, 1, 1).
Vector3.xAxis|Vector3.xAxis: Vector3|(1, 0, 0).
Vector3.yAxis|Vector3.yAxis: Vector3|(0, 1, 0).
Vector3.zAxis|Vector3.zAxis: Vector3|(0, 0, 1).
Vector3.fromNormalId|Vector3.fromNormalId(normal: Enum.NormalId) -> Vector3|The unit vector of a face.
Vector3.fromAxis|Vector3.fromAxis(axis: Enum.Axis) -> Vector3|The unit vector of an axis.
Vector2.new|Vector2.new(x: number?, y: number?) -> Vector2|A 2D vector.
Vector2.zero|Vector2.zero: Vector2|(0, 0).
Vector2.one|Vector2.one: Vector2|(1, 1).
CFrame.new|CFrame.new(x, y, z) / CFrame.new(pos: Vector3, lookAt: Vector3?) -> CFrame|A coordinate frame: a position, and optionally a rotation facing lookAt.
CFrame.Angles|CFrame.Angles(rx: number, ry: number, rz: number) -> CFrame|A rotation from angles in radians (applied Z, Y, X).
CFrame.fromEulerAnglesXYZ|CFrame.fromEulerAnglesXYZ(rx: number, ry: number, rz: number) -> CFrame|Same as CFrame.Angles.
CFrame.fromEulerAnglesYXZ|CFrame.fromEulerAnglesYXZ(rx: number, ry: number, rz: number) -> CFrame|A rotation applied Z, X, Y.
CFrame.fromOrientation|CFrame.fromOrientation(rx: number, ry: number, rz: number) -> CFrame|Same as fromEulerAnglesYXZ (matches Orientation).
CFrame.lookAt|CFrame.lookAt(at: Vector3, target: Vector3, up: Vector3?) -> CFrame|A CFrame at at, facing target.
CFrame.lookAlong|CFrame.lookAlong(at: Vector3, direction: Vector3, up: Vector3?) -> CFrame|A CFrame at at, facing along direction.
CFrame.fromAxisAngle|CFrame.fromAxisAngle(axis: Vector3, angle: number) -> CFrame|A rotation of angle radians about axis.
CFrame.fromMatrix|CFrame.fromMatrix(pos: Vector3, vx: Vector3, vy: Vector3, vz: Vector3?) -> CFrame|A CFrame from a position and rotation columns.
CFrame.identity|CFrame.identity: CFrame|No translation, no rotation.
Color3.new|Color3.new(r: number?, g: number?, b: number?) -> Color3|A colour from components in 0–1.
Color3.fromRGB|Color3.fromRGB(r: number, g: number, b: number) -> Color3|A colour from components in 0–255.
Color3.fromHSV|Color3.fromHSV(h: number, s: number, v: number) -> Color3|A colour from hue, saturation and value in 0–1.
Color3.fromHex|Color3.fromHex(hex: string) -> Color3|A colour from "#rrggbb" (or "rgb", with or without #).
Color3.toHSV|Color3.toHSV(color: Color3) -> (number, number, number)|Hue, saturation and value.
UDim.new|UDim.new(scale: number, offset: number) -> UDim|One GUI dimension: a fraction of the parent plus pixels.
UDim2.new|UDim2.new(xScale: number, xOffset: number, yScale: number, yOffset: number) -> UDim2|A GUI size or position.
UDim2.fromScale|UDim2.fromScale(x: number, y: number) -> UDim2|Scale only.
UDim2.fromOffset|UDim2.fromOffset(x: number, y: number) -> UDim2|Pixels only.
TweenInfo.new|TweenInfo.new(time: number?, style: Enum.EasingStyle?, direction: Enum.EasingDirection?, repeatCount: number?, reverses: boolean?, delay: number?) -> TweenInfo|How a TweenService tween plays (defaults 1 s, Quad, Out).
BrickColor.new|BrickColor.new(name: string | number | Color3) -> BrickColor|A BrickColor by name, number or nearest colour.
BrickColor.random|BrickColor.random() -> BrickColor|A random BrickColor.
NumberRange.new|NumberRange.new(min: number, max: number?) -> NumberRange|A range of numbers.
NumberSequence.new|NumberSequence.new(n: number | {NumberSequenceKeypoint}) -> NumberSequence|A number curve over 0–1 (particles, beams).
NumberSequenceKeypoint.new|NumberSequenceKeypoint.new(time: number, value: number, envelope: number?) -> NumberSequenceKeypoint|One point of a NumberSequence.
ColorSequence.new|ColorSequence.new(c: Color3 | {ColorSequenceKeypoint}, c1: Color3?) -> ColorSequence|A colour gradient over 0–1.
ColorSequenceKeypoint.new|ColorSequenceKeypoint.new(time: number, color: Color3) -> ColorSequenceKeypoint|One point of a ColorSequence.
Ray.new|Ray.new(origin: Vector3, direction: Vector3) -> Ray|A half-line (prefer Workspace:Raycast).
RaycastParams.new|RaycastParams.new() -> RaycastParams|Options for Workspace:Raycast: FilterDescendantsInstances, FilterType, IgnoreWater, CollisionGroup.
OverlapParams.new|OverlapParams.new() -> OverlapParams|Options for Workspace:GetPartBoundsInBox / InRadius / InPart.
Region3.new|Region3.new(min: Vector3, max: Vector3) -> Region3|An axis-aligned box.
Rect.new|Rect.new(minX: number, minY: number, maxX: number, maxY: number) -> Rect|A 2D rectangle.
Random.new|Random.new(seed: number?) -> Random|A random generator: NextNumber, NextInteger, NextUnitVector, Shuffle.
DateTime.now|DateTime.now() -> DateTime|The current time.
DateTime.fromUnixTimestamp|DateTime.fromUnixTimestamp(seconds: number) -> DateTime|A time from Unix seconds.
DateTime.fromUnixTimestampMillis|DateTime.fromUnixTimestampMillis(ms: number) -> DateTime|A time from Unix milliseconds.
DateTime.fromIsoDate|DateTime.fromIsoDate(iso: string) -> DateTime?|A time from an ISO 8601 string.
PhysicalProperties.new|PhysicalProperties.new(density: number, friction: number, elasticity: number, frictionWeight: number?, elasticityWeight: number?) -> PhysicalProperties|Custom physical properties for a part.
Font.new|Font.new(family: string, weight: Enum.FontWeight?, style: Enum.FontStyle?) -> Font|A font face.
Font.fromEnum|Font.fromEnum(font: Enum.Font) -> Font|The Font of a legacy Enum.Font.
Font.fromName|Font.fromName(name: string, weight: Enum.FontWeight?, style: Enum.FontStyle?) -> Font|A built-in font family by name.
Font.fromId|Font.fromId(id: number, weight: Enum.FontWeight?, style: Enum.FontStyle?) -> Font|A font family by asset id.
Axes.new|Axes.new(...: Enum.Axis | Enum.NormalId) -> Axes|A set of axes.
Faces.new|Faces.new(...: Enum.NormalId) -> Faces|A set of faces.
`;

export interface Doc { sig: string; doc: string; notes?: string[] }

let parsed: Map<string, Doc> | null = null;

/** Luau and Roblox globals by full name ("task.wait", "Vector3.new"). */
export function stdDocs(): Map<string, Doc> {
  if (parsed) return parsed;
  parsed = new Map();
  for (const line of TABLE.split("\n")) {
    if (!line.trim()) continue;
    const [name, sig, doc] = line.split("|");
    parsed.set(name, { sig, doc });
  }
  return parsed;
}
