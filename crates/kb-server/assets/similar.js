// Suchseite: zeigt die wühlende Katze, solange eine Suche läuft, und holt den
// Block „Ähnliche Inhalte“ nach, damit die Treffer nicht auf ihn warten. Ohne
// dieses Skript führt dort ein Link zum Ergebnis.
(function () {
  "use strict";

  function searching(text) {
    var p = document.createElement("p");
    p.className = "searching";
    p.setAttribute("role", "status");
    var cat = document.createElement("span");
    cat.className = "cat";
    cat.setAttribute("aria-hidden", "true");
    p.append(cat, text);
    return p;
  }

  // Erst nach einem Moment, sonst blitzt sie bei schnellen Suchen nur auf.
  var form = document.querySelector(".search-form");
  var timer = null, shown = null;
  form.addEventListener("submit", function () {
    clearTimeout(timer);
    timer = setTimeout(function () {
      if (!shown) form.after(shown = searching("Suche läuft …"));
    }, 300);
  });
  // „Zurück“ im Browser kann diese Seite samt Katze wieder hervorholen.
  window.addEventListener("pageshow", function () {
    clearTimeout(timer);
    if (shown) shown.remove();
    shown = null;
  });

  var box = document.querySelector("[data-similar]");
  if (!box) return;
  var link = box.querySelector("p");
  var wait = searching("Sucht nach Verwandtem …");
  link.replaceWith(wait);
  fetch(box.getAttribute("data-similar"), { redirect: "error" })
    .then(function (res) {
      if (!res.ok) throw new Error();
      return res.text();
    })
    .then(function (html) {
      var found = new DOMParser().parseFromString(html, "text/html").getElementById("aehnlich");
      box.replaceWith(document.adoptNode(found));
    })
    .catch(function () { wait.replaceWith(link); });
})();
