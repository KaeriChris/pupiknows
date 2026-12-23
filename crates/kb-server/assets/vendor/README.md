# Eingebaute Fremd-Bibliotheken

Jede Datei ist in fester Version eingecheckt. Die SHA-256-Prüfsumme steht zusätzlich
im Code (`src/assets.rs`) und wird von einem Test geprüft; eine veränderte Datei lässt
die CI scheitern.

| Datei | Herkunft | Version | Lizenz | SHA-256 |
| --- | --- | --- | --- | --- |
| `htmx-2.0.11.min.js` | npm `htmx.org`, `dist/htmx.min.js` (Tarball-Integrität `sha512-Thx/WtpeOQqSrqBCw/A1cwGJGg4UrVa3+sW0GmrM3p4gJgO89ecH4qtbnyzDDWFvBTqjnIMCgELTNt636dtamA==` gegen die Registry geprüft) | 2.0.11 | 0BSD (`htmx-LICENSE`) | `d6fdc75f204e6bdefa99b69bf1e6d4ac69b8a364f77929f45c13476b4000f717` |
| `sortable-1.15.7.min.js` | npm `sortablejs`, `Sortable.min.js` (Tarball-Integrität `sha512-Kk8wLQPlS+yi1ZEf48a4+fzHa4yxjC30M/Sr2AnQu+f/MPwvvX9XjZ6OWejiz8crBsLwSq8GHqaxaET7u6ux0A==` gegen die Registry geprüft) | 1.15.7 | MIT (`sortable-LICENSE`) | `bf4241bc73fef7f11c59a283a69fe8051cdd31c6d8ff5a2b9ba219e7831fcf76` |
| `pdfjs-6.5.438-pdf.min.mjs` | npm `pdfjs-dist` 6.5.438, `build/pdf.min.mjs` (Tarball-Integrität `sha512-vg8Pw1x+AFKy4AMDvhuWl5cOYV8d698UoEANoFFhc79hqXDnZQqnOXoxw3HG907WHOg1JYOvLhP756boddFxpA==` gegen die Registry geprüft) | 6.5.438 | Apache-2.0 (`pdfjs-LICENSE`) | `3a88402882cfa3e7e72c2c9b5149f52f0f88baf1c5b62aa11a41abdbc2072440` |
| `pdfjs-6.5.438-pdf.worker.min.mjs` | dieselbe Quelle, `build/pdf.worker.min.mjs` | 6.5.438 | Apache-2.0 (`pdfjs-LICENSE`) | `1e64c8240e54735ec5913b37acd5134747799cb8c6bb3777c70adbc01232d2aa` |
| `pdfjs-6.5.438-openjpeg_nowasm_fallback.js` | dieselbe Quelle, `wasm/openjpeg_nowasm_fallback.js` (JPEG 2000 ohne WebAssembly) | 6.5.438 | BSD-2-Clause und Apache-2.0 (`pdfjs-openjpeg-LICENSE`) | `2855f1590e7fd7abbbf204cd13a5c09d30c92fe2c9313fb72b64aa763fe8b4f3` |
| `pdfjs-6.5.438-jbig2_nowasm_fallback.js` | dieselbe Quelle, `wasm/jbig2_nowasm_fallback.js` (JBIG2 ohne WebAssembly) | 6.5.438 | BSD-3-Clause und Apache-2.0 (`pdfjs-jbig2-LICENSE`) | `70150223396487e1ccfef7eac61fc780074ad7fcc9e843b702a8a3bc23107494` |

pdf.js läuft ohne WebAssembly (`useWasm: false`), weil die CSP kein
`'wasm-unsafe-eval'` erlaubt; die `.wasm`-Dateien sind deshalb nicht eingebaut.
Ebenfalls nicht eingebaut: Viewer-Oberfläche, Text- und Link-Ebene, Skript-Sandbox
(`pdf.sandbox`), Standardschriften und CMaps.
