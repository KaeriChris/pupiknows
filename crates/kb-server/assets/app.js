// Katzalog – kleine Helfer ohne Inline-Skripte (CSP: script-src 'self').
// Wird im <head> geladen, damit das Theme vor dem ersten Zeichnen steht.
(function () {
  "use strict";
  var KEY = "kb-theme";
  var ORDER = ["auto", "light", "dark"];
  var LABEL = { auto: "Darstellung: automatisch", light: "Darstellung: hell", dark: "Darstellung: dunkel" };

  function read() {
    try {
      var v = window.localStorage.getItem(KEY);
      return ORDER.indexOf(v) >= 0 ? v : "auto";
    } catch (e) {
      return "auto";
    }
  }

  function apply(mode) {
    var root = document.documentElement;
    if (mode === "auto") root.removeAttribute("data-theme");
    else root.setAttribute("data-theme", mode);
    var btn = document.getElementById("theme-toggle");
    if (btn) {
      btn.textContent = LABEL[mode];
      btn.setAttribute("aria-label", LABEL[mode] + " (wechseln)");
    }
  }

  apply(read());

  // Katze beim Suchen, je Browser abschaltbar.
  var CAT_KEY = "kb-cat";

  function catOff() {
    try { return window.localStorage.getItem(CAT_KEY) === "off"; } catch (e) { return false; }
  }

  function applyCat(off) {
    document.documentElement.toggleAttribute("data-cat-off", off);
    var btn = document.getElementById("cat-toggle");
    if (btn) btn.textContent = off ? "Suchkatze: aus" : "Suchkatze: an";
  }

  applyCat(catOff());

  // Stärke-Anzeige: nur ein Hinweis, die Prüfung macht der Server.
  function strength(input) {
    var box = document.getElementById(input.getAttribute("data-strength"));
    if (!box) return;
    var min = parseInt(input.getAttribute("data-min") || input.getAttribute("minlength") || "15", 10);
    var text = box.querySelector(".meter-text");
    var initial = text.textContent;
    input.addEventListener("input", function () {
      var v = input.value;
      var n = Array.from(v).length;
      var words = v.trim().split(/\s+/).filter(Boolean).length;
      var level, msg, color;
      if (n === 0) { level = 0; msg = initial; color = ""; }
      else if (n < min) { level = Math.round(n / min * 40); msg = "Noch " + (min - n) + " Zeichen."; color = "var(--danger)"; }
      else if (n < min + 5 && words < 3) { level = 65; msg = "Ausreichend. Länger ist besser."; color = "var(--warn)"; }
      else { level = 100; msg = "Stark."; color = ""; }
      box.style.setProperty("--level", level + "%");
      if (color) box.style.setProperty("--meter", color); else box.style.removeProperty("--meter");
      text.textContent = msg;
    });
  }


  // Eigener Ausschnitt fürs Profilbild. Das Bild bleibt im Browser (blob:-URL);
  // geschickt werden nur x, y, Kantenlänge und die gesehene Bildgröße.
  // Der Server prüft die Werte selbst, das hier ist nur Bedienkomfort.
  function cropper(form) {
    var file = form.querySelector("input[data-crop-file]");
    var toggle = form.querySelector("input[data-crop-toggle]");
    var box = form.querySelector("[data-cropper]");
    var view = box.querySelector(".crop-view");
    var img = view.querySelector("img");
    var zoom = box.querySelector("input[data-crop-zoom]");
    var fx = form.querySelector("input[name=crop_x]");
    var fy = form.querySelector("input[name=crop_y]");
    var fs = form.querySelector("input[name=crop_size]");
    var fw = form.querySelector("input[name=crop_width]");
    var fh = form.querySelector("input[name=crop_height]");
    var fields = [fx, fy, fs, fw, fh];
    var V = 240, MIN = 16;
    var url = null, nw = 0, nh = 0, base = 1, s = 1, ox = 0, oy = 0, drag = null;

    function ready() { return toggle.checked && nw > 0; }
    function clamp(v, lo, hi) { return Math.min(hi, Math.max(lo, v)); }

    function render() {
      ox = clamp(ox, V - nw * s, 0);
      oy = clamp(oy, V - nh * s, 0);
      img.style.setProperty("transform", "translate(" + ox + "px," + oy + "px) scale(" + s + ")");
      var size = Math.min(Math.round(V / s), nw, nh);
      fx.value = clamp(Math.round(-ox / s), 0, nw - size);
      fy.value = clamp(Math.round(-oy / s), 0, nh - size);
      fs.value = size;
      fw.value = nw;
      fh.value = nh;
    }

    function sync() {
      var on = ready();
      box.hidden = !(toggle.checked && url);
      for (var i = 0; i < fields.length; i++) fields[i].disabled = !on;
      if (on) render();
    }

    function setZoom(z) {
      z = clamp(z, 1, Number(zoom.max));
      zoom.value = z;
      var cx = (V / 2 - ox) / s, cy = (V / 2 - oy) / s;
      s = base * z;
      ox = V / 2 - cx * s;
      oy = V / 2 - cy * s;
      render();
    }

    function reset() {
      if (url) URL.revokeObjectURL(url);
      url = null; nw = nh = 0;
      img.removeAttribute("src");
      var f = file.files && file.files[0];
      if (f) { url = URL.createObjectURL(f); img.src = url; }
      sync();
    }

    img.addEventListener("load", function () {
      nw = img.naturalWidth; nh = img.naturalHeight;
      var short = Math.min(nw, nh);
      // Zu kleine Bilder: kein eigener Ausschnitt, der Server schneidet mittig zu.
      if (short < MIN) { nw = nh = 0; sync(); return; }
      base = V / short;
      // Höchstens so weit zoomen, dass der Ausschnitt mindestens MIN Pixel groß bleibt.
      zoom.max = Math.max(1, Math.min(5, short / MIN));
      s = base; zoom.value = 1;
      ox = (V - nw * s) / 2; oy = (V - nh * s) / 2;
      sync();
    });
    img.addEventListener("error", function () {
      // Kann der Browser das Bild nicht zeigen, bleibt der automatische Zuschnitt.
      nw = nh = 0;
      sync();
    });
    file.addEventListener("change", reset);
    toggle.addEventListener("change", sync);
    zoom.addEventListener("input", function () { if (nw) setZoom(Number(zoom.value)); });

    view.addEventListener("pointerdown", function (e) {
      if (!nw) return;
      drag = { id: e.pointerId, x: e.clientX - ox, y: e.clientY - oy };
      view.setPointerCapture(e.pointerId);
    });
    view.addEventListener("pointermove", function (e) {
      if (!drag || e.pointerId !== drag.id) return;
      ox = e.clientX - drag.x; oy = e.clientY - drag.y;
      render();
    });
    function end(e) { if (drag && e.pointerId === drag.id) drag = null; }
    view.addEventListener("pointerup", end);
    view.addEventListener("pointercancel", end);
    view.addEventListener("wheel", function (e) {
      if (!nw) return;
      e.preventDefault();
      setZoom(Number(zoom.value) * (e.deltaY < 0 ? 1.1 : 1 / 1.1));
    }, { passive: false });
    view.addEventListener("keydown", function (e) {
      if (!nw) return;
      var step = e.shiftKey ? 40 : 10;
      // Pfeiltasten schieben das Bild, wie beim Ziehen.
      if (e.key === "ArrowLeft") ox -= step;
      else if (e.key === "ArrowRight") ox += step;
      else if (e.key === "ArrowUp") oy -= step;
      else if (e.key === "ArrowDown") oy += step;
      else if (e.key === "+" || e.key === "=") { e.preventDefault(); setZoom(Number(zoom.value) * 1.1); return; }
      else if (e.key === "-") { e.preventDefault(); setZoom(Number(zoom.value) / 1.1); return; }
      else return;
      e.preventDefault();
      render();
    });

    reset();
  }

  // Ablagefeld: Ziehen, Auswählen oder Einfügen (Strg+V). Jede Datei geht einzeln
  // an den Server, mit Fortschritt; ohne JavaScript schickt das Formular alle auf
  // einmal. Meldungen kommen als Text vom Server und landen nur in textContent.
  function dropzone(form) {
    var drop = form.querySelector("[data-drop]");
    var input = drop.querySelector("input[type=file]");
    var list = form.querySelector("[data-drop-list]");
    var submit = form.querySelector("[data-drop-submit]");
    var csrf = form.querySelector("input[name=csrf]").value;
    // Angaben zum Einordnen: alle Felder außer Token und Datei.
    function meta() {
      var out = [];
      new FormData(form).forEach(function (v, k) {
        if (k !== "csrf" && k !== "file") out.push([k, v]);
      });
      return out;
    }
    var queue = [], busy = false, done = 0;

    // Mit JavaScript lädt jede Auswahl sofort hoch; der Knopf wird nicht gebraucht.
    submit.remove();
    input.required = false;

    function pad(n) { return (n < 10 ? "0" : "") + n; }
    function shotName(type, n) {
      var d = new Date();
      var ext = type === "image/jpeg" ? "jpg" : type === "image/webp" ? "webp" : "png";
      return "Screenshot " + d.getFullYear() + "-" + pad(d.getMonth() + 1) + "-" + pad(d.getDate()) +
        " " + pad(d.getHours()) + "-" + pad(d.getMinutes()) + "-" + pad(d.getSeconds()) +
        (n > 1 ? " (" + n + ")" : "") + "." + ext;
    }

    function row(name) {
      var li = document.createElement("li");
      var n = document.createElement("span");
      n.className = "name";
      n.textContent = name;
      var bar = document.createElement("progress");
      bar.max = 100;
      bar.value = 0;
      var msg = document.createElement("span");
      msg.className = "msg";
      msg.textContent = "Wartet …";
      li.appendChild(n);
      li.appendChild(bar);
      li.appendChild(msg);
      list.hidden = false;
      list.appendChild(li);
      return { li: li, name: n, bar: bar, msg: msg };
    }

    // Browser nennen Bilder aus der Zwischenablage oft nur „image.png“.
    function generic(name) { return !name || /^image\.(png|jpe?g|gif|webp)$/i.test(name); }

    function add(files, pasted) {
      // Ziel und Angaben merken, wenn die Datei dazukommt, nicht erst beim Hochladen.
      var target = meta();
      var shots = 0;
      for (var i = 0; i < files.length; i++) {
        var f = files[i];
        var name = f.name;
        if (pasted && generic(name)) {
          shots++;
          name = shotName(f.type, shots);
        }
        queue.push({ file: f, name: name, meta: target, ui: row(name) });
      }
      next();
    }

    function finish(item, ok, text, entry) {
      item.ui.li.className = ok ? "is-ok" : "is-error";
      item.ui.bar.remove();
      item.ui.msg.textContent = text;
      if (ok && /^\d+$/.test(entry || "")) {
        var a = document.createElement("a");
        a.className = "name";
        a.href = "/eintrag/" + entry;
        // Neuer Tab: Diese Seite zu verlassen würde laufende Uploads abbrechen.
        a.target = "_blank";
        a.rel = "noopener";
        a.textContent = item.name;
        item.ui.name.replaceWith(a);
      }
      if (ok) done++;
    }

    function next() {
      if (busy) return;
      var item = queue.shift();
      if (!item) {
        if (done > 0) {
          // Link zum Neuladen steht immer unter der letzten Datei.
          var link = list.querySelector(".reload");
          if (!link) {
            var a = document.createElement("a");
            a.href = "/ablage";
            a.textContent = "Seite neu laden (zeigt offene Fragen zu Regeln)";
            link = document.createElement("li");
            link.className = "reload";
            link.appendChild(a);
          }
          list.appendChild(link);
        }
        return;
      }
      busy = true;
      item.ui.msg.textContent = "Lädt hoch …";
      var data = new FormData();
      data.append("csrf", csrf);
      item.meta.forEach(function (kv) { data.append(kv[0], kv[1]); });
      data.append("file", item.file, item.name);
      var xhr = new XMLHttpRequest();
      xhr.open("POST", form.getAttribute("action"));
      xhr.setRequestHeader("X-KB-Upload", "1");
      xhr.upload.addEventListener("progress", function (e) {
        if (e.lengthComputable) item.ui.bar.value = Math.round(e.loaded / e.total * 100);
      });
      xhr.addEventListener("load", function () {
        var text = (xhr.responseText || "").slice(0, 300);
        var ok = xhr.status === 200;
        if (!text || (xhr.getResponseHeader("Content-Type") || "").indexOf("text/plain") !== 0) {
          text = ok ? "Abgelegt." : "Fehler " + xhr.status + ". Bitte Seite neu laden.";
        }
        finish(item, ok, text, xhr.getResponseHeader("X-KB-Entry"));
        busy = false;
        next();
      });
      xhr.addEventListener("error", function () {
        finish(item, false, "Verbindung unterbrochen.");
        busy = false;
        next();
      });
      xhr.send(data);
    }

    input.addEventListener("change", function () {
      if (input.files.length) add(input.files, false);
      input.value = "";
    });
    ["dragenter", "dragover"].forEach(function (t) {
      drop.addEventListener(t, function (e) {
        e.preventDefault();
        drop.classList.add("is-over");
      });
    });
    ["dragleave", "drop"].forEach(function (t) {
      drop.addEventListener(t, function () { drop.classList.remove("is-over"); });
    });
    drop.addEventListener("drop", function (e) {
      e.preventDefault();
      if (e.dataTransfer && e.dataTransfer.files.length) add(e.dataTransfer.files, false);
    });
    // Einfügen überall auf der Seite, außer beim Tippen in Feldern.
    document.addEventListener("paste", function (e) {
      var t = e.target;
      if (t && (t.isContentEditable || /^(INPUT|TEXTAREA)$/.test(t.tagName))) return;
      var files = e.clipboardData ? e.clipboardData.files : [];
      if (!files.length) return;
      e.preventDefault();
      add(files, true);
    });
  }

  // Aufgeklappte Menüs schließen: Klick daneben oder Escape (Fokus zurück auf den Knopf).
  function menus() {
    var OPEN = "details.menu[open], details.account[open]";
    document.addEventListener("click", function (e) {
      var open = document.querySelectorAll(OPEN);
      for (var i = 0; i < open.length; i++) if (!open[i].contains(e.target)) open[i].open = false;
    });
    document.addEventListener("keydown", function (e) {
      var open = e.key === "Escape" && document.querySelector(OPEN);
      if (!open) return;
      open.open = false;
      open.querySelector("summary").focus();
    });
  }

  document.addEventListener("DOMContentLoaded", function () {
    menus();
    var zones = document.querySelectorAll("form[data-dropzone]");
    for (var z = 0; z < zones.length; z++) dropzone(zones[z]);
    var croppers = document.querySelectorAll("form [data-cropper]");
    for (var c = 0; c < croppers.length; c++) cropper(croppers[c].closest("form"));
    var inputs = document.querySelectorAll("input[data-strength]");
    for (var i = 0; i < inputs.length; i++) strength(inputs[i]);
    var cat = document.getElementById("cat-toggle");
    if (cat) {
      applyCat(catOff());
      cat.addEventListener("click", function () {
        var off = !document.documentElement.hasAttribute("data-cat-off");
        try { window.localStorage.setItem(CAT_KEY, off ? "off" : "on"); } catch (e) { /* privat-Modus */ }
        applyCat(off);
      });
    }

    var btn = document.getElementById("theme-toggle");
    if (!btn) return;
    apply(read());
    btn.addEventListener("click", function () {
      var next = ORDER[(ORDER.indexOf(read()) + 1) % ORDER.length];
      try { window.localStorage.setItem(KEY, next); } catch (e) { /* privat-Modus */ }
      apply(next);
    });
  });
})();
