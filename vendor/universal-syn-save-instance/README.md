# UniversalSynSaveInstance (bundled, unmodified)

`saveinstance()` in Rove runs this script. It is shipped here, unmodified, so saving
does not depend on Codeberg (often 30+ s to answer) or GitHub (the original repository
was taken down in November 2026).

- `saveinstance.luau`: UniversalSynSaveInstance by phoriah and contributors,
  https://codeberg.org/phoriah/UniversalSynSaveInstance (commit 6639321110d3,
  28 Nov 2026). Licensed under the GNU Affero General Public License v3.0: see
  `LICENSE`. Its source is this file, unmodified.
- `SomeHub-StreamBuffer.luau`, `SomeHub-UniversalMethodFinder.luau`: helper modules the
  script loads, from https://codeberg.org/phoriah/SomeHub (commit ba076d029a9b),
  CC0 1.0: see `SomeHub-LICENSE`.

Rove writes the helpers into the workspace's `ussi_cache/` folder, where the script
looks when its own download fails, and loads the script from this copy.
To update: replace the files with newer upstream versions and update the commits above.
