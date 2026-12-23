// Knowledgebase – Ansichten für PDF und JSON auf der Eintragsseite.
//
// Beide holen die Datei über denselben Download wie „Herunterladen“ (gleiche
// Rechteprüfung auf dem Server) und zeigen sie nur hier an:
// - PDF: pdf.js (lokal eingebaut), jede Seite als Bild auf einem <canvas>.
//   Keine Text- und keine Link-Ebene, kein Formular, keine Skripte aus dem PDF.
// - JSON: Baum aus <details>, Werte nur über textContent, nie als HTML.
"use strict";

/** Hinweis im Ansichtsfeld anzeigen (nur Text). */
function say(box, text) {
  const p = document.createElement("p");
  p.className = "hint";
  p.textContent = text;
  box.replaceChildren(p);
}

/** Unsichtbare Zeichen und Richtungswechsel (z. B. U+202E) werden zu Leerzeichen,
 * damit angezeigter Text nicht anders aussieht, als er ist. Zeilenumbruch und Tab bleiben. */
const HIDDEN = /[\u0000-\u0008\u000B-\u001F\u007F-\u009F\u00AD\u061C\u180E\u200B-\u200F\u202A-\u202E\u2060-\u2069\uFEFF\uFFF9-\uFFFB]/g;
function clean(text) {
  return text.replace(HIDDEN, " ");
}

/** Datei laden; Fehler werden zu einem kurzen deutschen Hinweis. */
async function load(url) {
  const res = await fetch(url, { credentials: "same-origin", cache: "no-store" });
  if (!res.ok) throw new Error("Die Datei ließ sich nicht laden (" + res.status + ").");
  return res;
}

// ---------------------------------------------------------------- PDF

/** Höchstens so viele Pixel je Seite, damit große Seiten den Tab nicht sprengen. */
const MAX_PIXELS = 16 * 1024 * 1024;

async function pdfView(box) {
  const base = box.dataset.static;
  say(box, "PDF wird geladen …");
  let pdfjs;
  try {
    pdfjs = await import(base + "/pdf.min.mjs");
  } catch (e) {
    say(box, "Die PDF-Ansicht ließ sich nicht starten.");
    return;
  }
  pdfjs.GlobalWorkerOptions.workerSrc = base + "/pdf.worker.min.mjs";

  let doc;
  try {
    const data = new Uint8Array(await (await load(box.dataset.src)).arrayBuffer());
    // Ohne onPassword endet ein geschütztes PDF mit PasswordException.
    const task = pdfjs.getDocument({
      data,
      // Bilddekoder ohne WebAssembly (CSP ohne 'wasm-unsafe-eval').
      useWasm: false,
      wasmUrl: base + "/",
      enableXfa: false,
      // Nichts nachladen: keine Schriften, keine CMaps von außen.
      useWorkerFetch: false,
      disableAutoFetch: true,
      stopAtErrors: false,
    });
    doc = await task.promise;
  } catch (e) {
    say(box, e && e.name === "PasswordException"
      ? "Dieses PDF ist mit einem Passwort geschützt und kann hier nicht angezeigt werden."
      : "Dieses PDF lässt sich nicht anzeigen. Herunterladen geht trotzdem.");
    return;
  }

  const head = document.createElement("p");
  head.className = "hint";
  head.textContent = doc.numPages === 1 ? "1 Seite" : doc.numPages + " Seiten";
  const pages = document.createElement("div");
  pages.className = "pdf-pages";
  box.replaceChildren(head, pages);

  // Platzhalter für alle Seiten; gezeichnet wird erst, wenn eine Seite sichtbar wird.
  const slots = [];
  for (let n = 1; n <= doc.numPages; n++) {
    const slot = document.createElement("figure");
    slot.className = "pdf-page";
    slot.dataset.page = String(n);
    const cap = document.createElement("figcaption");
    cap.className = "hint";
    cap.textContent = "Seite " + n;
    slot.appendChild(cap);
    pages.appendChild(slot);
    slots.push(slot);
  }

  // Gezeichnet wird nur, was in der Nähe der Sicht liegt; Seiten weit außerhalb
  // geben ihr Canvas wieder frei, damit lange PDFs den Speicher nicht füllen.
  let queue = Promise.resolve();
  function release(slot) {
    slot.dataset.want = "";
    const c = slot.querySelector("canvas");
    if (c) {
      c.width = 0;
      c.height = 0;
      c.remove();
    }
    slot.dataset.drawn = "";
  }
  function draw(slot) {
    slot.dataset.want = "1";
    if (slot.dataset.drawn) return;
    slot.dataset.drawn = "1";
    // Eine Seite nach der anderen, damit der Tab ruhig bleibt.
    queue = queue.then(async function () {
      // Inzwischen weggescrollt: gar nicht erst zeichnen.
      if (!slot.dataset.want) {
        slot.dataset.drawn = "";
        return;
      }
      try {
        const page = await doc.getPage(Number(slot.dataset.page));
        const width = Math.max(200, pages.clientWidth);
        const unit = page.getViewport({ scale: 1 });
        const ratio = window.devicePixelRatio || 1;
        let scale = (width / unit.width) * ratio;
        if (unit.width * unit.height * scale * scale > MAX_PIXELS) {
          scale = Math.sqrt(MAX_PIXELS / (unit.width * unit.height));
        }
        const vp = page.getViewport({ scale });
        const canvas = document.createElement("canvas");
        canvas.width = Math.floor(vp.width);
        canvas.height = Math.floor(vp.height);
        canvas.setAttribute("role", "img");
        canvas.setAttribute("aria-label", "Seite " + slot.dataset.page);
        // Feste Höhe vorab, damit die Liste beim Freigeben nicht springt.
        slot.style.minHeight = Math.round(vp.height / ratio) + "px";
        slot.insertBefore(canvas, slot.firstChild);
        await page.render({
          canvas,
          viewport: vp,
          annotationMode: pdfjs.AnnotationMode.DISABLE,
        }).promise;
        page.cleanup();
        if (!slot.dataset.want) release(slot);
      } catch (e) {
        if (slot.querySelector("p.hint")) return;
        const p = document.createElement("p");
        p.className = "hint";
        p.textContent = "Diese Seite ließ sich nicht zeichnen.";
        slot.insertBefore(p, slot.firstChild);
      }
    });
  }

  if ("IntersectionObserver" in window) {
    const seen = new IntersectionObserver(function (items) {
      items.forEach(function (it) {
        if (it.isIntersecting) draw(it.target);
        else release(it.target);
      });
    }, { root: pages, rootMargin: "1500px 0px" });
    slots.forEach(function (s) { seen.observe(s); });
  } else {
    slots.forEach(draw);
  }
}

// ---------------------------------------------------------------- JSON

/** So viele Kinder zeigt ein Knoten auf einmal; der Rest kommt per Knopf. */
const CHUNK = 500;
/** So viele Zeichen zeigt die Rohansicht, wenn das JSON kaputt ist. */
const RAW_CHARS = 20000;

/** Zahl so, wie sie in der Datei steht (JSON.parse würde sie runden). */
class Num {
  constructor(text) {
    this.text = text;
  }
}

/** Zahlen mit ihrem Originaltext behalten, wo der Browser ihn liefert. */
function keepNumbers(key, value, context) {
  if (typeof value !== "number") return value;
  if (context && typeof context.source === "string") return new Num(context.source);
  return value;
}

function scalar(v) {
  const s = document.createElement("span");
  if (v === null) {
    s.className = "j-null";
    s.textContent = "null";
  } else if (typeof v === "string") {
    s.className = "j-str";
    s.textContent = clean(JSON.stringify(v));
  } else if (v instanceof Num) {
    s.className = "j-num";
    s.textContent = v.text;
  } else if (typeof v === "number") {
    // Ohne Originaltext: eine ungenaue Zahl als solche kennzeichnen.
    s.className = "j-num";
    s.textContent = String(v) + (Number.isInteger(v) && !Number.isSafeInteger(v) ? " (gerundet)" : "");
  } else {
    s.className = "j-bool";
    s.textContent = String(v);
  }
  return s;
}

function keyLabel(key) {
  const k = document.createElement("span");
  k.className = "j-key";
  k.textContent = typeof key === "number" ? String(key) : clean(JSON.stringify(key));
  return k;
}

function summaryText(v) {
  if (Array.isArray(v)) return "[ " + v.length + (v.length === 1 ? " Eintrag ]" : " Einträge ]");
  const n = Object.keys(v).length;
  return "{ " + n + (n === 1 ? " Feld }" : " Felder }");
}

/** Ein Knoten; Kinder werden erst beim Aufklappen gebaut. */
function node(key, v, open) {
  if (v === null || typeof v !== "object" || v instanceof Num) {
    const row = document.createElement("div");
    row.className = "j-row";
    if (key !== undefined) {
      row.appendChild(keyLabel(key));
      row.appendChild(document.createTextNode(": "));
    }
    row.appendChild(scalar(v));
    return row;
  }
  const d = document.createElement("details");
  d.className = "j-node";
  const sum = document.createElement("summary");
  if (key !== undefined) {
    sum.appendChild(keyLabel(key));
    sum.appendChild(document.createTextNode(": "));
  }
  const meta = document.createElement("span");
  meta.className = "j-meta";
  meta.textContent = summaryText(v);
  sum.appendChild(meta);
  d.appendChild(sum);

  const list = document.createElement("div");
  list.className = "j-children";
  d.appendChild(list);
  const keys = Array.isArray(v) ? null : Object.keys(v);
  const total = keys ? keys.length : v.length;
  let shown = 0;

  function more() {
    const end = Math.min(total, shown + CHUNK);
    for (; shown < end; shown++) {
      const k = keys ? keys[shown] : shown;
      list.appendChild(node(k, v[k], false));
    }
    if (shown < total) {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "btn-quiet";
      b.textContent = "Weitere " + Math.min(CHUNK, total - shown) + " von " + (total - shown) + " zeigen";
      b.addEventListener("click", function () {
        b.remove();
        more();
      });
      list.appendChild(b);
    }
  }

  d.addEventListener("toggle", function () {
    if (d.open && shown === 0) more();
  });
  d.open = open;
  if (open) more();
  return d;
}

async function jsonView(box) {
  say(box, "JSON wird geladen …");
  let text;
  try {
    text = await (await load(box.dataset.src)).text();
  } catch (e) {
    say(box, e.message);
    return;
  }
  if (text.charCodeAt(0) === 0xfeff) text = text.slice(1);
  let value;
  try {
    value = JSON.parse(text, keepNumbers);
  } catch (e) {
    // Kein gültiges JSON: wenigstens den Anfang als Text zeigen.
    say(box, "Diese Datei ist kein gültiges JSON. Hier der Anfang als Text:");
    const pre = document.createElement("pre");
    pre.className = "text-excerpt";
    pre.textContent = clean(text.slice(0, RAW_CHARS));
    box.appendChild(pre);
    return;
  }
  const tree = document.createElement("div");
  tree.className = "json-tree";
  tree.appendChild(node(undefined, value, true));
  box.replaceChildren(tree);
}

// ---------------------------------------------------------------- Start

document.querySelectorAll("[data-viewer]").forEach(function (box) {
  const run = box.dataset.viewer === "pdf" ? pdfView : box.dataset.viewer === "json" ? jsonView : null;
  if (run) run(box);
});
