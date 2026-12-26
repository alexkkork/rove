// Open in Rove: the buttons. Runs in the extension's isolated world on
// roblox.com game pages (the manifest's two match patterns). It reads the
// page and adds plain links to play.rove.wtf; it makes no requests, stores
// nothing, reads no cookies and uses no extension API.
//
// - One "Open in Rove" link under the Play button (or, when a page has no
//   Play button, a small one under the game's title).
// - One small link on each public or friends server card whose full server
//   id (job id) is in the page: copied there from Roblox's own data by
//   page.js, or written in the card by Roblox or another tool. Roblox itself
//   shows only 9 characters of the id, which is not enough to join.
// Selectors and why: NOTES.md.
(function () {
  "use strict";

  var L = RoveLink; // core.js
  var here = L.fromLocation(location);
  if (!here) return;

  var PLAY = "#game-details-play-button-container";
  var TITLE = "h1.game-name";
  var CARD = 'li[class*="game-server-item"]';
  var JOIN = '.game-server-join-btn, [class*="game-server-join"]';
  // How long a page may take to show its Play button before the small link
  // goes under the title instead.
  var PLAY_WAIT_MS = 8000;
  var started = Date.now();
  var main = null;

  var NOTE = " in Rove (play.rove.wtf). You pick the accounts there; nothing joins until you press Launch.";

  function roveMark() {
    var ns = "http://www.w3.org/2000/svg";
    var svg = document.createElementNS(ns, "svg");
    svg.setAttribute("viewBox", "180 245 624 540");
    svg.setAttribute("class", "rove-oir-mark");
    svg.setAttribute("aria-hidden", "true");
    svg.setAttribute("focusable", "false");
    var d = [
      "M190 384 L262 266 Q271 252 290 252 L622 252 A175 175 0 0 1 622 602 L590 602 L768 778 L565 778 L380 602 L328 602 L360 541 Q372 517 357 500 L345 492 Z M196 388 L602 388 A50 50 0 0 1 602 488 L372 488 Q361 488 352 494 Z",
      "M188 393 Q191 389 196 392 L338 495 Q352 506 345 520 L318 572 L318 778 L200 778 L200 425 Q200 410 192 401 Q186 396 188 393 Z",
    ];
    for (var i = 0; i < d.length; i++) {
      var path = document.createElementNS(ns, "path");
      if (i === 0) path.setAttribute("fill-rule", "evenodd");
      path.setAttribute("d", d[i]);
      svg.appendChild(path);
    }
    return svg;
  }

  function makeLink(kind, text, href, title) {
    var a = document.createElement("a");
    a.className = "rove-oir " + kind;
    a.setAttribute("href", href);
    a.setAttribute("target", "_blank");
    a.setAttribute("rel", "noopener noreferrer");
    a.setAttribute("title", title);
    a.appendChild(roveMark());
    var label = document.createElement("span");
    label.className = "rove-oir-label";
    label.textContent = text;
    a.appendChild(label);
    // The browser opens the link; the page's own click handlers don't need it.
    a.addEventListener("click", function (event) {
      event.stopPropagation();
    });
    return a;
  }

  function placeMain() {
    var href = L.link(here.place, here.job);
    var text = here.job ? "Open server in Rove" : "Open in Rove";
    var title = (here.job ? "Open this server" : "Open this game") + NOTE;
    if (!main || !main.isConnected) main = document.querySelector("a.rove-oir-main");
    if (main) {
      // Already there: keep it pointing at the address's game (a page that
      // changes game without reloading would otherwise keep the old one).
      if (main.getAttribute("href") !== href) {
        main.setAttribute("href", href);
        main.setAttribute("title", title);
        var label = main.querySelector(".rove-oir-label");
        if (label) label.textContent = text;
      }
      return;
    }
    if (!href) return;
    var play = document.querySelector(PLAY);
    if (play && play.parentNode) {
      main = makeLink("rove-oir-main", text, href, title);
      play.parentNode.insertBefore(main, play.nextSibling);
      return;
    }
    if (Date.now() - started < PLAY_WAIT_MS) return;
    var heading = document.querySelector(TITLE);
    if (!heading || !heading.parentNode) return;
    var row = heading.parentNode.classList.contains("game-title-row") ? heading.parentNode : heading;
    if (!row.parentNode) return;
    main = makeLink("rove-oir-main rove-oir-small", text, href, title);
    row.parentNode.insertBefore(main, row.nextSibling);
  }

  function isPrivate(card) {
    return /(^|\s)rbx-private-/.test(card.className) || !!card.closest("#rbx-private-running-games");
  }

  // The one full job id a card carries, or null (none, or more than one).
  function cardJob(card) {
    var copied = card.getAttribute("data-rove-job");
    if (L.isJobId(copied)) return copied.toLowerCase();
    var found = [];
    var add = function (job) {
      if (job && found.indexOf(job) < 0) found.push(job);
    };
    var els = [card].concat(Array.prototype.slice.call(card.querySelectorAll("*")));
    for (var i = 0; i < els.length; i++) {
      var el = els[i];
      if (el.closest(".rove-oir")) continue;
      for (var j = 0; j < el.attributes.length; j++) {
        var attr = el.attributes[j];
        if (attr.name === "data-rove-job" || attr.name === "data-rove-place") continue;
        var value = attr.value.trim();
        if (attr.name.indexOf("data-") === 0 && L.isJobId(value)) add(value.toLowerCase());
        else if (attr.name === "href") add(L.jobFromHref(value));
      }
    }
    L.jobsInText(card.textContent).forEach(add);
    return found.length === 1 ? found[0] : null;
  }

  function cardPlace(card) {
    var copied = card.getAttribute("data-rove-place");
    if (L.isPlaceId(copied)) return copied;
    var holder = card.querySelector("[data-placeid]") || card.closest("[data-placeid]");
    var place = holder && holder.getAttribute("data-placeid");
    return L.isPlaceId(place) ? place : here.place;
  }

  function syncCard(card) {
    var link = card.querySelector("a.rove-oir-server");
    var job = isPrivate(card) ? null : cardJob(card);
    var href = job ? L.link(cardPlace(card), job) : null;
    if (!href) {
      if (link) link.remove();
      return;
    }
    if (link) {
      if (link.getAttribute("href") !== href) link.setAttribute("href", href);
      return;
    }
    link = makeLink("rove-oir-server", "Open in Rove", href, "Open this server" + NOTE);
    var join = card.querySelector(JOIN);
    var after = join && join.parentNode && join.parentNode.matches("span[data-placeid]") ? join.parentNode : join;
    if (after && after.parentNode) after.parentNode.insertBefore(link, after.nextSibling);
    else (card.querySelector(".game-server-details") || card.querySelector(".card-item") || card).appendChild(link);
  }

  var queued = false;

  function scan() {
    queued = false;
    var now = L.fromLocation(location);
    if (!now) {
      // No longer a game page (an address change without a reload).
      var ours = document.querySelectorAll("a.rove-oir");
      for (var k = 0; k < ours.length; k++) ours[k].remove();
      main = null;
      return;
    }
    here = now;
    placeMain();
    var cards = document.querySelectorAll(CARD);
    for (var i = 0; i < cards.length; i++) syncCard(cards[i]);
  }

  function queue() {
    if (queued) return;
    queued = true;
    setTimeout(scan, 100);
  }

  function onlyOurs(record) {
    if (record.type !== "childList") return false;
    var nodes = Array.prototype.slice.call(record.addedNodes).concat(Array.prototype.slice.call(record.removedNodes));
    for (var i = 0; i < nodes.length; i++) {
      var node = nodes[i];
      if (!(node.nodeType === 1 && node.classList.contains("rove-oir"))) return false;
    }
    return nodes.length > 0;
  }

  new MutationObserver(function (records) {
    for (var i = 0; i < records.length; i++) {
      if (!onlyOurs(records[i])) {
        queue();
        return;
      }
    }
  }).observe(document.documentElement, {
    childList: true,
    subtree: true,
    characterData: true,
    attributes: true,
    attributeFilter: ["data-rove-job", "data-rove-place"],
  });
  scan();
  // The title fallback needs one look after the wait even on a quiet page.
  setTimeout(queue, PLAY_WAIT_MS + 50);
})();
