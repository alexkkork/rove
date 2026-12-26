# Open in Rove: what the extension relies on in Roblox's pages

Read on 26 Dec 2026 from five logged-out page views (www.roblox.com/games/1818 four times, two of them the
real-page test runs, and /games/start?placeId=1818 once). Nothing signed in. The Servers tab a signed-in
visitor sees was read from the markup in Roblox's own ServerList bundle (`…-ServerList.js` on js.rbxcdn.com),
which those page views loaded anyway: logged out, Roblox shows no server list and doesn't even ask for one.

When Roblox changes a page, re-run `node extension/test/browser.mjs --real` (see README.md) and update this file
with what changed.

## Which pages

| Address | Place | Server (job id) |
|---|---|---|
| `/games/<placeId>[/<slug>]`, also after a locale (`/de/games/...`, `/pt-br/games/...`) | the path | `gameInstanceId` in the query, if any |
| `/games/start?placeId=<id>[&gameInstanceId=<uuid>]` (Roblox's own join link; its code builds these, and tools share them as "join this server" links) | `placeId` (any case) | `gameInstanceId` (any case) |

The start page renders the normal game page at the same address (the query stays), so it gets the same button,
labelled "Open server in Rove" when a server is named. Anything else under `/games/` (the games list, `start`
without a place) gets nothing. The page also keeps its place in `#game-detail-meta-data[data-place-id]`; the
extension goes by the address, which is what the visitor asked for.

## Game page

| What | Selector | Notes |
|---|---|---|
| Play button | `#game-details-play-button-container` | A server-rendered `div` inside `div.game-buttons-container`; React renders `button[data-testid="play-button"]` (class `foundation-web-button … game-play-button-lg`) into it. The Rove link goes right after the container, i.e. outside React's root, so React never meets it. |
| Under it | `ul.favorite-follow-vote-share` | Favorite and votes; the Rove link sits between the two. |
| Title | `h1.game-name` inside `div.game-title-row` | Fallback: when no Play button shows within 8 s, a small link goes right after the title row. Neither found: no link. |
| Theme | `body.light-theme` / `color-mode-light`, `body.dark-theme` / `color-mode-dark` | Rove's dark button on light, its light button on dark. |

UUIDs that are **not** job ids also sit in the page: `#game-detail-meta-data[data-page-id]` and
`head[data-machine-id]`. The extension only looks for ids inside server cards.

## Servers tab (signed in)

Rendered by React into `#game-instances` (the tab pane). One section per list, `type` being `friends`,
`public` (headed "Other Servers") or `private`:

```html
<div id="rbx-<type>-running-games" class="stack server-list-section" data-placeid="1818" data-showshutdown="true">
  <div class="container-header">…<h2 class="server-list-header">…</h2>…</div>
  <ul id="rbx-<type>-game-server-item-container" class="card-list rbx-<type>-game-server-item-container">
    <li class="rbx-<type>-game-server-item col-md-3 col-sm-4 col-xs-6">
      <div class="card-item card-item-<type>-server">
        <div class="player-thumbnails-container">…</div>
        <div class="rbx-<type>-game-server-details game-server-details">
          <div class="text-info rbx-game-status rbx-<type>-game-server-status text-overflow">7 of 8 people max</div>
          …gauge, icons…
          <span data-placeid="1818"><button class="btn-full-width btn-control-xs rbx-<type>-game-server-join game-server-join-btn …">Join</button></span>
          <div class="server-id-text text-info xsmall">ID: 3a4e-4f5b</div>   <!-- public cards only -->
        </div>
      </div>
    </li>
  </ul>
  <div class="rbx-<type>-running-games-footer">…Load More…</div>
</div>
```

- The card shows only **characters 9-17** of the job id (`id.substring(9, 18)`, e.g. `3a4e-4f5b`): not enough
  to join. The full id is not in the markup; it is the `id` prop of the component that renders the `<li>`
  (props `{id, placeId, serverListType, vipServerId, accessCode, …}`), which React 18 keeps on the element as
  `li["__reactFiber$<random>"].return.memoizedProps`.
- An extension's isolated world can't see that property, so `src/page.js` runs in the page's world
  (manifest `"world": "MAIN"`, Chrome 111+, Firefox 128+) and copies, for each public or friends card, `id` into
  `data-rove-job` and `placeId` into `data-rove-place`. It copies only when the 9 characters the card shows match
  (React reuses cards for other servers; a mismatch means stale props) and never for private servers
  (`rbx-private-…` classes, `vipServerId` or `accessCode` set). It reads; it calls nothing and changes no page object.
- `src/content.js` then adds the small link after the Join button's `span[data-placeid]`. It also takes a full id
  the card carries itself (a `data-*` attribute holding exactly a UUID, a link with `gameInstanceId=`, or a UUID
  in the card's text, as other tools print), and skips a card that carries two different ids.
- The card's place comes from `data-rove-place`, else the Join button's `span[data-placeid]`, else the section's
  `data-placeid`, else the page's place.
- Logged out (as on 26 Dec): `#game-instances` holds only "There are currently no running experiences." and no
  server request is made, so there are no server links. The real-page test checks exactly that.

## If Roblox changes

| Change | Effect |
|---|---|
| Play container renamed or gone | small link under the title after 8 s |
| Title renamed too | no link (never a stray button) |
| Card classes renamed | no server links |
| React internals change (fiber key, props) | no server links from page.js; ids written in the markup still work |
| Roblox starts printing full ids | they are picked up from the markup without page.js |

## Differences from the wave C plan (arch §4.7)

- **page.js in the page's world.** The plan expected the job id in the card's markup ("none visible → no
  per-server buttons"). On today's page it never is, so without page.js the per-server buttons would never show.
  page.js needs no permission and makes no request; it is the only code that runs in the page's world.
- **Firefox 128 (not 115), Chrome 111 (not 109).** `"world": "MAIN"` in the manifest needs Firefox 128 and Chrome
  111. Firefox 127 and older also refuse `data_collection_permissions`, which addons.mozilla.org requires of new
  add-ons since 3 Nov 2025; MDN notes Firefox below 128 (non-ESR) can no longer receive signed updates anyway.
- **A link, not `window.open`.** Each button is an `<a target="_blank" rel="noopener noreferrer">`: the same new
  tab, plus middle-click and "copy link address", and the opened tab gets no referrer.
- **Zips written by build.mjs.** Stored entries, sorted, one fixed timestamp, no extra fields: the same bytes on
  every machine without depending on the installed `zip`.
- **Roblox's join links** (`/games/start?placeId=&gameInstanceId=`) are handled too: the job id is in the address.
