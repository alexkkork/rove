# Default property values for Instance.new objects

When a script creates an object with `Instance.new` and reads a property it never
set, Roblox answers the class default (`TextLabel.TextColor3` is 27, 42, 53, a
`ParticleEmitter` emits white, `TextBox.BackgroundColor3` is 163, 162, 165).
Scripts can and do compare these exactly, so Rove's defaults are measured on a real
Roblox server rather than taken from a description of the API.

`rust-client/src/rust_host/instance_new_defaults.rs` is a sorted table of
`(class, property, value)` with the value in Rove's tagged JSON: every property a
fresh instance of every creatable class answers on Roblox, numbers exact to the bit.
It is static data: no memory is used until a lookup. The constructor catalog
(`runtime/class-constructors-745.json`) is kept in line with the same measurement:
its values, the default `Name` (the curve classes are called "Instance"), the
classes Roblox refuses to create, and the capability some classes need to be
created (`The current thread cannot create 'Noise' (lacking capability RobloxScript)`).

## Where it applies

An object made here holds the catalog's values; for anything else it reads the
table before Rove's older hand-written fallbacks (`world.rs`,
`get_property_from_node`). A missing value on an object the server sent still
errors unless the object was received in full, because then the server didn't send
it.

Some properties are views of another one and are computed, not stored, as on
Roblox: a BrickColor twin of a Color3 (`BackgroundColor`, `BorderColor`,
`TextColor`, `BodyColors.HeadColor`, adornment `Color`) is the closest brick colour,
`Font` is the legacy font of `FontFace`, and `FontSize` the smallest legacy size
holding `TextSize`. Writing the view writes the property behind it.

Reads of properties the API marks not scriptable fail with `X is not a valid member
of ...` (unless a child has the name), and reads that need a capability the thread
lacks fail with `The current thread cannot read 'X' (lacking capability C)`; both
come from `reflection.tsv`.

## Regenerating

    python3 tools/gen-instance-defaults.py probe vendor/roblox-player-scripts-745/API-Dump.json OUT 60
    # run each OUT/chunkNN.lua with ~/bin/oc-luau, saving the output as OUT/chunkNN.raw
    python3 tools/gen-instance-defaults.py table OUT/chunk*.raw > rust-client/src/rust_host/instance_new_defaults.rs
    python3 tools/gen-instance-defaults.py catalog runtime/class-constructors-745.json OUT/chunk*.raw

The same probe run under `rove run --script` (with `setthreadidentity(2)` first,
since oc-luau runs at a game script's identity) gives lines to diff against the
Roblox ones. Left out of the table: Name, ClassName and Parent (handled on their
own), per-instance identifiers, and what depends on the measuring server's 800x600
viewport (AbsoluteSize, DiagonalFieldOfView and similar).
