// Zeigt sofort, wenn sich an der offenen Seite etwas ändert und wer gerade
// bearbeitet. Der Server meldet nur einen Zähler und Namen; ein Board holt sich
// danach selbst neu, Karten und Notizen bieten das Neuladen an. Ohne dieses
// Skript geht alles weiter, nur eben nicht von selbst.
(function () {
  "use strict";
  var box = document.querySelector("[data-live]");
  if (!box || !window.EventSource) return;
  var url = box.getAttribute("data-live");
  // Nicht `location`: Nach einem abgelehnten Formular steht dort dessen Adresse.
  var page = url.replace(/\/live$/, "");
  var revision = box.getAttribute("data-revision");
  var editing = box.hasAttribute("data-editing");
  var form = document.querySelector("[data-live-edit]");
  var source = null, retry = null, over = false;

  var note = box.appendChild(document.createElement("p"));
  var people = box.appendChild(document.createElement("p"));
  note.hidden = people.hidden = true;

  function say(text, reload) {
    // Nur bei neuem Text ändern, sonst liest ein Screenreader ihn doppelt vor.
    if (note.dataset.text === text) return;
    note.dataset.text = text;
    note.textContent = text;
    note.hidden = !text;
    if (reload) link("Neu laden", function (e) {
      if (!unsaved()) return;
      e.preventDefault();
      say("Beim Neuladen geht dein angefangener Text verloren. Speichere ihn am besten zuerst.");
      link("Trotzdem neu laden");
    });
  }

  function link(text, onclick) {
    var a = document.createElement("a");
    a.href = page;
    a.textContent = text;
    if (onclick) a.addEventListener("click", onclick);
    note.append(" ", a);
  }

  // Hat jemand etwas eingetippt, das noch nicht gespeichert ist? Was der Server
  // abgelehnt hat, steht schon als Vorgabe im Feld, das Formular ist markiert.
  function unsaved() {
    return !!document.querySelector("main [data-unsaved]") || Array.from(document.querySelectorAll("main textarea, main input:not([type=hidden])"))
      .some(function (i) { return i.value !== i.defaultValue; });
  }

  function editors(names) {
    var last = names.pop();
    var text = !last ? "" : names.length
      ? names.join(", ") + " und " + last + " bearbeiten das gerade."
      : last + " bearbeitet das gerade.";
    if (people.textContent !== text) people.textContent = text;
    people.hidden = !text;
  }

  // ------------------------------------------------------- Board neu holen

  var loading = false, again = false;

  function board() { return document.querySelector("main > .board"); }

  // Solange jemand zieht oder ein Zug noch gespeichert wird (board.js).
  function busy() { return board().hasAttribute("data-busy"); }

  function refresh() {
    if (loading || busy()) { again = true; return; }
    loading = true;
    again = false;
    fetch(page, { headers: { "X-KB-Live": "1" }, redirect: "error" })
      .then(function (res) {
        if (!res.ok) throw new Error();
        return res.text();
      })
      .then(function (html) {
        var doc = new DOMParser().parseFromString(html, "text/html");
        if (busy()) { again = true; return; }
        if (!swap(doc)) {
          say("Das Board wurde geändert.", true);
          return;
        }
        revision = doc.querySelector("[data-live]").getAttribute("data-revision");
        say("");
      })
      .catch(function () { say("Das Board wurde geändert.", true); })
      .then(function () {
        loading = false;
        if (again && !busy()) refresh();
      });
  }

  // Woran ein Feld nach dem Austausch wiederzuerkennen ist.
  function twin(root, input) {
    return Array.from(root.querySelectorAll("input[name=title]")).find(function (i) {
      return i.form.getAttribute("action") === input.form.getAttribute("action");
    });
  }

  // Setzt das neue Board ein. Angefangener Text, aufgeklappte Listen, Fokus und
  // Bildlauf bleiben. false: Für angefangenen Text gibt es keinen Platz mehr.
  function swap(doc) {
    var old = board(), fresh = doc.querySelector("main > .board");
    var active = document.activeElement;
    var typed = Array.from(old.querySelectorAll("input[name=title]")).filter(function (i) { return i.value !== i.defaultValue; });
    if (!typed.every(function (i) { return twin(fresh, i); })) return false;

    typed.forEach(function (i) { twin(fresh, i).value = i.value; });
    old.querySelectorAll("[data-list] > details[open]").forEach(function (d) {
      var list = fresh.querySelector('[data-list="' + d.parentNode.getAttribute("data-list") + '"] > details');
      if (list) list.open = true;
    });
    var focus = null;
    if (old.contains(active)) {
      var card = active.closest("[data-card]"), list = active.closest("[data-list]");
      if (active.name === "title") focus = twin(fresh, active);
      else if (card) focus = fresh.querySelector('[data-card="' + card.getAttribute("data-card") + '"] > a');
      else if (list) focus = fresh.querySelector('[data-list="' + list.getAttribute("data-list") + '"] > details > summary');
    }
    var range = active.name === "title" ? [active.selectionStart, active.selectionEnd] : null;
    var left = old.scrollLeft;

    fresh = document.adoptNode(fresh);
    old.replaceWith(fresh);
    fresh.scrollLeft = left;
    if (focus) {
      focus.focus({ preventScroll: true });
      if (range) focus.setSelectionRange(range[0], range[1]);
    }
    var title = document.querySelector("main > h1");
    title.textContent = doc.querySelector("main > h1").textContent;
    document.title = doc.title;
    document.dispatchEvent(new Event("kb:board"));
    return true;
  }

  document.addEventListener("kb:frei", function () { if (again) refresh(); });

  // ------------------------------------------------------- Meldungen

  function changed() {
    if (board()) refresh();
    else if (editing) say("Inzwischen wurde gespeichert. Wenn du speicherst, siehst du zuerst den Unterschied.");
    else say("Hier wurde etwas geändert.", true);
  }

  function open() {
    if (source || over) return;
    clearTimeout(retry);
    var edits = editing || (form && form.open);
    source = new EventSource(url + (edits ? "?bearbeiten=ja" : ""));
    source.addEventListener("stand", function (e) {
      var lines = e.data.split("\n");
      if (lines.shift() !== revision) changed();
      editors(lines);
    });
    source.addEventListener("ende", function () {
      over = true;
      close();
      editors([]);
      say("Diese Seite wird nicht mehr aktualisiert: Du bist abgemeldet oder hast keinen Zugriff mehr.", true);
    });
    source.addEventListener("error", function () {
      // Bei einem Abbruch verbindet der Browser selbst neu, nach einer
      // Ablehnung (etwa: zu viele offene Seiten) nicht.
      if (!source || source.readyState !== EventSource.CLOSED) return;
      close();
      editors([]);
      retry = setTimeout(open, 60000);
    });
  }

  function close() {
    clearTimeout(retry);
    if (source) source.close();
    source = null;
  }

  // Verdeckte Seiten brauchen keine Meldungen. Wer bearbeitet, bleibt sichtbar.
  function visible() {
    if (!document.hidden) open();
    else if (!editing && !(form && form.open)) close();
  }

  document.addEventListener("visibilitychange", visible);
  window.addEventListener("pagehide", close);
  window.addEventListener("pageshow", function (e) { if (e.persisted) visible(); });
  if (form) form.addEventListener("toggle", function () { close(); visible(); });
  visible();
})();
