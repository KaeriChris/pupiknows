// Karten und Listen eines Boards ziehen (SortableJS). Nur Bedienkomfort: Rechte
// und Ziel prüft der Server, und ohne dieses Skript gehen dieselben Schritte
// mit den Formularen.
(function () {
  "use strict";
  var board = document.querySelector("[data-board]");
  if (!board) return;

  // Nach „Karte anlegen“ steht die Liste in der Adresse: gleich weitertippen.
  var target = /^#liste-\d+$/.test(location.hash) && document.getElementById(location.hash.slice(1));
  var field = target && target.querySelector(".board-add input[name=title]");
  // Erst nach dem Laden: Der Sprung zur Liste nimmt den Fokus sonst wieder weg.
  if (field) window.addEventListener("load", function () { setTimeout(function () { field.focus(); }, 0); });

  if (!window.Sortable) return;
  var alertBox = document.querySelector("[data-board-alert]");
  // Eine Änderung nach der anderen, damit die Reihenfolge stimmt.
  var last = Promise.resolve();
  var stale = false;
  var held = false;
  var sortables = [];
  // Noch nicht gespeicherte Änderungen: vor dem Verlassen der Seite nachfragen.
  var open = 0;
  window.addEventListener("beforeunload", function (e) { if (open && !stale) e.preventDefault(); });

  function say(text) {
    alertBox.textContent = text;
    alertBox.hidden = !text;
  }

  function send(url, fields) {
    var data = new URLSearchParams(fields);
    data.set("csrf", board.getAttribute("data-board"));
    return fetch(url, { method: "POST", body: data, headers: { "X-KB-Board": "1" }, redirect: "error", keepalive: true })
      .then(function (res) {
        if (res.status === 204) return;
        // Nur kurzer Text vom Server; eine ganze Seite gehört nicht in die Meldung.
        var plain = (res.headers.get("Content-Type") || "").indexOf("text/plain") === 0;
        return (plain ? res.text() : Promise.resolve("")).then(function (text) {
          throw new Error(text.slice(0, 300) || "Bitte die Seite neu laden.");
        });
      }, function () {
        throw new Error("Keine Verbindung oder abgemeldet. Bitte die Seite neu laden.");
      });
  }

  function count() {
    board.querySelectorAll("[data-cards]").forEach(function (cards) {
      var list = cards.closest("[data-list]");
      var ids = Array.from(cards.querySelectorAll("[data-card]"), function (c) { return c.getAttribute("data-card"); });
      list.querySelector("[data-count]").textContent = ids.length;
      // Löschen gilt nur für die Karten, die hier zu sehen sind.
      list.querySelector("[data-seen]").value = ids.join(",");
    });
  }

  // Der Nachbar zählt beim Loslassen, gesendet wird vielleicht erst später.
  function neighbour(item, attr) {
    var next = item.nextElementSibling;
    return (next && next.getAttribute(attr)) || "";
  }

  // Solange gezogen oder gespeichert wird, tauscht live.js das Board nicht aus.
  function busy() {
    var now = held || open > 0;
    board.toggleAttribute("data-busy", now);
    if (!now) document.dispatchEvent(new Event("kb:frei"));
  }

  function store(url, fields) {
    say("");
    open++;
    busy();
    last = last.then(function () {
      if (!stale) return send(url, fields);
    }).catch(function (e) {
      stale = true;
      say("Nicht verschoben. " + e.message);
      // Was hier zu sehen ist, stimmt nicht mehr sicher: nichts weiter ziehen.
      sortables.forEach(function (s) { s.option("disabled", true); });
      board.classList.add("is-stale");
    }).then(function () { open--; busy(); });
  }

  var still = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  // Auf Touch-Geräten erst nach kurzem Halten ziehen, sonst ließe sich nicht scrollen.
  var common = {
    animation: still ? 0 : 150, delay: 200, delayOnTouchOnly: true, ghostClass: "is-ghost",
    onChoose: function () { held = true; busy(); },
    onUnchoose: function () { held = false; busy(); }
  };

  function setup() {
    sortables = Array.from(board.querySelectorAll("[data-cards]"), function (el) {
      return new window.Sortable(el, Object.assign({}, common, {
        group: "cards",
        draggable: "[data-card]",
        onEnd: function (e) {
          if (e.from === e.to && e.oldDraggableIndex === e.newDraggableIndex) return;
          count();
          store("/karte/" + e.item.getAttribute("data-card") + "/verschieben", {
            list: e.to.getAttribute("data-cards"),
            before: neighbour(e.item, "data-card")
          });
        }
      }));
    });
    sortables.push(new window.Sortable(board, Object.assign({}, common, {
      draggable: "[data-list]",
      handle: ".board-list-head",
      onEnd: function (e) {
        if (e.oldDraggableIndex === e.newDraggableIndex) return;
        store("/liste/" + e.item.getAttribute("data-list") + "/verschieben", { before: neighbour(e.item, "data-list") });
      }
    })));
  }
  setup();

  // live.js hat das Board durch den neuen Stand ersetzt. Der stimmt wieder,
  // auch nach einem abgelehnten Zug.
  document.addEventListener("kb:board", function () {
    sortables.forEach(function (s) { s.destroy(); });
    sortables = [];
    stale = false;
    board = document.querySelector("[data-board]");
    // Das Schreibrecht kann inzwischen fehlen.
    if (board) setup();
  });
})();
