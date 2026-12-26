# Open in Rove (browser extension)

Adds an **Open in Rove** button to Roblox game pages. It opens the game in Rove's web app,
[play.rove.wtf](https://play.rove.wtf), where you pick the accounts to join with. Nothing joins until you
press Launch there.

- Under the Play button on every game page, `www.roblox.com/games/<id>`, also in other languages
  (`/de/games/<id>`).
- On each server in the Servers tab, a small button that opens that exact server.
- On Roblox's join links (`www.roblox.com/games/start?placeId=…&gameInstanceId=…`), the main button opens the
  server the link names.

Chrome, Edge and other Chromium browsers (111 or newer) and Firefox (128 or newer). Version 1.0.0 goes with
Rove 1.00.

## Permissions and privacy

- **No permissions.** The only site access is to Roblox game pages (`https://www.roblox.com/games/*` and
  `https://www.roblox.com/*/games/*`), to add the buttons. The browser describes that as reading and changing
  your data on www.roblox.com.
- **Nothing collected, stored or sent.** No requests, no storage, no analytics, no remote code. It never reads
  cookies and never touches your Roblox sign-in.
- **The links carry only the place id and the server id**, for example
  `https://play.rove.wtf/#/launch?place=1818&src=extension`. Both sit after the `#`, which browsers never send to
  any server. The tab opens without a referrer, so play.rove.wtf doesn't learn which Roblox page you came from.
- **One small script runs in the page's own context** (`src/page.js`). Roblox's server cards show only 9
  characters of a server's id. The full id is in data the page already holds, which an extension can't
  otherwise read. The script copies that id into the card (`data-rove-job`) so the button can use it. It only
  reads and calls nothing of Roblox's. Details: [NOTES.md](NOTES.md).

## Install it yourself

Build first (Node 18 or newer, no packages):

```sh
node extension/build.mjs
```

This writes `extension/dist/chrome/`, `extension/dist/firefox/` and the two zips
(`open-in-rove-chrome-1.0.0.zip`, `open-in-rove-firefox-1.0.0.zip`). The zips are byte-for-byte reproducible,
and the build prints their sha256.

- **Chrome / Edge:** open `chrome://extensions` (`edge://extensions`), turn on Developer mode, click
  **Load unpacked** and pick `extension/dist/chrome` (or the folder you unzipped the Chrome zip into).
- **Firefox:** open `about:debugging#/runtime/this-firefox`, click **Load Temporary Add-on…** and pick
  `extension/dist/firefox/manifest.json`. Firefox drops temporary add-ons when it restarts; a permanent install
  needs the add-on signed by addons.mozilla.org (below).

## Tests

```sh
node --test extension/test/*.test.mjs        # link format, manifests, icons, no network/storage code, reproducible zips
PLAYWRIGHT_MODULE=/path/to/node_modules/playwright CHROMIUM_PATH=/path/to/chromium \
  node extension/test/browser.mjs [--real] [--shots <dir>]
```

`browser.mjs` loads `dist/chrome` into Chromium's new headless mode. Use Chromium or Chrome for Testing, since
branded Chrome no longer accepts `--load-extension`. It serves `test/fixtures/game.html` at www.roblox.com
addresses through request interception: friends, public and private server cards, cards whose id is only in
React's props, cards with ids in the markup, Load More, a card reused for another server, and pages with no
Play button or no title. Any other request fails the run. `--real` adds one logged-out view of
www.roblox.com/games/1818. play.rove.wtf is answered locally in both modes.

## Publishing (the owner's steps)

Nothing is published yet. Until then, anyone can install the zip as above.

- **Chrome Web Store:** needs a developer account, which costs a one-time registration fee (5 USD), so the
  owner decides. Upload `open-in-rove-chrome-1.0.0.zip`. Privacy tab: single purpose "adds an Open in Rove
  button to Roblox game pages"; site access justification "to add the button to www.roblox.com game pages";
  data use "does not collect or use user data"; no remote code.
- **Microsoft Edge Add-ons:** free with a Microsoft Partner Center account. The same Chrome zip works.
- **Firefox (addons.mozilla.org):** free with a Firefox account. Upload `open-in-rove-firefox-1.0.0.zip`,
  listed, or unlisted to get a signed file to host yourself. The manifest already declares
  `data_collection_permissions: none`, which AMO requires of new add-ons. The code isn't minified or bundled,
  so AMO needs no separate source upload. The add-on id is `open-in-rove@rove.wtf`.

To release a new version, raise `version` in both manifests (the build refuses to run if they differ), rebuild
and upload the new zips.

## Files

| File | What |
|---|---|
| `manifest.chrome.json`, `manifest.firefox.json` | The two manifests (Chrome: `minimum_chrome_version`; Firefox: `browser_specific_settings.gecko`). |
| `src/core.js` | Reading the place and server from an address; building the link. No DOM, tested in Node. |
| `src/content.js`, `src/content.css` | The buttons (the extension's isolated world). |
| `src/page.js` | Copies each server card's full id from React's props into the card (the page's world). |
| `icons/` | Rove's purple R on a dark tile, 16/32/48/128 px. `tools/icons.mjs` redraws them from `icon.svg`. |
| `build.mjs` | Builds `dist/` and the zips. |
| `test/` | Node tests, the Playwright runner and the page fixture. |
| `NOTES.md` | The Roblox selectors the extension relies on, and what happens when they change. |
