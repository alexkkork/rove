// Open in Rove: the pieces that touch nothing (no DOM, no browser APIs), so
// the tests can run them in Node. Loaded as a classic content script just
// before content.js, in the same isolated world, which reads them as RoveLink.
//
// The link format is the one play.rove.wtf accepts (wave C contract §7):
//   https://play.rove.wtf/#/launch?place=<placeId>[&job=<jobId>]&src=extension
// Everything after "#" stays in the browser: no server sees the place or job.
var RoveLink = (function () {
  "use strict";

  var BASE = "https://play.rove.wtf/#/launch";
  // A place id is a positive whole number JavaScript holds exactly (what the
  // web app's own link reader, detect.ts, accepts).
  var PLACE = /^[1-9][0-9]{0,15}$/;
  var MAX_PLACE = 9007199254740991;
  var JOB = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
  var JOB_IN_TEXT = /(?<![0-9a-z-])[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(?![0-9a-z-])/gi;
  // An optional locale segment: /de/, /pt-br/, /zh_cn/ ...
  var LOCALE = "(?:[a-z]{2}(?:[-_][a-z0-9]{2,4})?/)?";
  // /games/<id> or /games/<id>/<slug>, maybe after a locale.
  var GAME_PATH = new RegExp("^/" + LOCALE + "games/([0-9]+)(?:/|$)", "i");
  // Roblox's own join link: /games/start?placeId=<id>[&gameInstanceId=<job>]
  var START_PATH = new RegExp("^/" + LOCALE + "games/start/?$", "i");

  function isPlaceId(value) {
    return typeof value === "string" && PLACE.test(value) && Number(value) <= MAX_PLACE;
  }

  function isJobId(value) {
    return typeof value === "string" && JOB.test(value);
  }

  // A query parameter by name, ignoring case (Roblox writes placeId and placeid).
  function param(search, name) {
    var want = name.toLowerCase();
    var found = null;
    new URLSearchParams(search || "").forEach(function (value, key) {
      if (found === null && key.toLowerCase() === want) found = value;
    });
    return found;
  }

  function jobParam(search) {
    var job = param(search, "gameInstanceId");
    return isJobId(job) ? job.toLowerCase() : null;
  }

  // The game (and server, when the address names one) a roblox.com address
  // is about: {place, job} or null when it isn't a game page.
  function fromLocation(loc) {
    var path = (loc && loc.pathname) || "";
    var search = (loc && loc.search) || "";
    var m = GAME_PATH.exec(path);
    if (m) return isPlaceId(m[1]) ? { place: m[1], job: jobParam(search) } : null;
    if (START_PATH.test(path)) {
      var place = param(search, "placeId");
      return isPlaceId(place) ? { place: place, job: jobParam(search) } : null;
    }
    return null;
  }

  // The play.rove.wtf link for a game, or one server of it; null when the
  // place or job isn't one Rove can take.
  function link(place, job) {
    if (!isPlaceId(place)) return null;
    var query = "place=" + place;
    if (job !== null && job !== undefined && job !== "") {
      if (!isJobId(job)) return null;
      query += "&job=" + job.toLowerCase();
    }
    return BASE + "?" + query + "&src=extension";
  }

  // The job id a link inside the page points at (Roblox's join links and
  // the like carry it as gameInstanceId), or null.
  function jobFromHref(href) {
    if (typeof href !== "string" || href.indexOf("?") < 0) return null;
    var query = href.slice(href.indexOf("?") + 1).split("#")[0];
    return jobParam(query);
  }

  // Every distinct full job id written in a text, lower case.
  function jobsInText(text) {
    var seen = [];
    if (typeof text !== "string") return seen;
    JOB_IN_TEXT.lastIndex = 0;
    var m;
    while ((m = JOB_IN_TEXT.exec(text)) !== null) {
      var job = m[0].toLowerCase();
      if (seen.indexOf(job) < 0) seen.push(job);
    }
    return seen;
  }

  return {
    BASE: BASE,
    isPlaceId: isPlaceId,
    isJobId: isJobId,
    fromLocation: fromLocation,
    link: link,
    jobFromHref: jobFromHref,
    jobsInText: jobsInText,
  };
})();
