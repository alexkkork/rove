// Open in Rove: the one part that runs in the page's own JavaScript world
// (manifest "world": "MAIN"). Roblox's server cards show only 9 characters
// of a server's id ("ID: 1a2b-3c4d", characters 9-17 of the job id) and keep
// the full id in the props React rendered the card from, which the
// extension's isolated world can't see. For each public or friends server
// card this copies that id into data-rove-job (and the place into
// data-rove-place), where content.js picks it up.
//
// It only reads: it calls nothing of Roblox's, changes no page object, sends
// nothing and stores nothing. A card gets an id only when the 9 characters it
// shows match it; private servers never get one. If Roblox changes how it
// renders, nothing is copied and the cards simply get no Rove button.
(function () {
  "use strict";

  var CARD = 'li[class*="game-server-item"]';
  var JOB = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
  var PLACE = /^[1-9][0-9]{0,15}$/;

  function fiberOf(el) {
    var keys = Object.keys(el);
    for (var i = 0; i < keys.length; i++) {
      if (keys[i].indexOf("__reactFiber$") === 0 || keys[i].indexOf("__reactInternalInstance$") === 0) return el[keys[i]];
    }
    return null;
  }

  // The server card component's props: the nearest owner of the <li> whose
  // props carry a string id plus the list type or place.
  function cardProps(el) {
    var fiber = fiberOf(el);
    for (var depth = 0; fiber && depth < 6; depth++, fiber = fiber.return) {
      var props = fiber.memoizedProps;
      if (props && typeof props === "object" && typeof props.id === "string" && ("serverListType" in props || "placeId" in props)) {
        return props;
      }
    }
    return null;
  }

  function read(card) {
    if (/(^|\s)rbx-private-/.test(card.className)) return null;
    var props;
    try {
      props = cardProps(card);
    } catch (e) {
      return null;
    }
    if (!props || props.vipServerId || props.accessCode) return null;
    var list = props.serverListType;
    if (list !== undefined && list !== "public" && list !== "friends") return null;
    var job = props.id;
    if (!JOB.test(job)) return null;
    var shown = card.querySelector(".server-id-text");
    if (shown && String(shown.textContent).indexOf(job.substring(9, 18)) < 0) return null;
    var place = props.placeId === undefined || props.placeId === null ? "" : String(props.placeId);
    return { job: job.toLowerCase(), place: PLACE.test(place) && Number(place) <= 9007199254740991 ? place : null };
  }

  function put(card, name, value) {
    if (value === null) {
      if (card.hasAttribute(name)) card.removeAttribute(name);
    } else if (card.getAttribute(name) !== value) {
      card.setAttribute(name, value);
    }
  }

  var queued = false;

  function scan() {
    queued = false;
    var cards = document.querySelectorAll(CARD);
    for (var i = 0; i < cards.length; i++) {
      var found = read(cards[i]);
      put(cards[i], "data-rove-job", found ? found.job : null);
      put(cards[i], "data-rove-place", found ? found.place : null);
    }
  }

  function queue() {
    if (queued) return;
    queued = true;
    setTimeout(scan, 80);
  }

  // Cards come and go (Servers tab, Refresh, Load More) and React reuses a
  // card for another server by changing its text, so both kinds count. The
  // attributes this script writes are not watched.
  new MutationObserver(queue).observe(document.documentElement, { childList: true, subtree: true, characterData: true });
  scan();
})();
