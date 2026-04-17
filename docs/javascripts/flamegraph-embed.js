/**
 * Auto-resize <object> flamegraph embeds and adapt their colors to the
 * active MkDocs Material color scheme (light / slate).
 *
 * Inferno-generated SVGs have a light background, black text, and warm
 * flame colors.  In dark mode we inject a stylesheet into each SVG
 * document that swaps the background and text to dark-theme equivalents
 * while leaving the flame rectangles untouched.
 */
(function () {
  "use strict";

  var EMBED_SELECTOR = ".flamegraph-embed .flamegraph-svg";
  var THEME_ATTR = "data-md-color-scheme";

  /* ---- Dark-mode CSS injected into each SVG document ---- */
  var DARK_STYLE_ID = "chronon-dark-theme";
  var DARK_CSS = [
    "#background stop:first-child { stop-color: #1e1e2e; }",
    "#background stop:last-child  { stop-color: #1a1a2e; }",
    "rect[fill='url(#background)'] { fill: #1e1e2e; }",
    /* Only restyle UI chrome  -  frame text stays dark for contrast on bright bars */
    "#title, #subtitle, #details, #unzoom, #search, #matched { fill: #cdd6f4 !important; }",
    "#frames > *:hover { stroke: #cdd6f4; }",
    "#search:hover, #search.show { opacity: 1; }",
  ].join("\n");

  /* ---- Detect current scheme ---- */
  function isDark() {
    var body = document.body;
    return body && body.getAttribute(THEME_ATTR) === "slate";
  }

  function forEachEmbed(fn) {
    document.querySelectorAll(EMBED_SELECTOR).forEach(fn);
  }

  /* ---- Inject or remove the dark stylesheet in an SVG document ---- */
  function applyTheme(svgDoc) {
    if (!svgDoc) return;
    var existing = svgDoc.getElementById(DARK_STYLE_ID);
    if (isDark()) {
      if (!existing) {
        var style = svgDoc.createElementNS("http://www.w3.org/2000/svg", "style");
        style.id = DARK_STYLE_ID;
        style.textContent = DARK_CSS;
        var svg = svgDoc.querySelector("svg");
        if (svg) svg.insertBefore(style, svg.firstChild);
      }
    } else {
      if (existing) existing.remove();
    }
  }

  function applyThemeAll() {
    forEachEmbed(function (obj) {
      try { applyTheme(obj.contentDocument); } catch (_) {}
    });
  }

  /* ---- Resize <object> to match SVG content height ---- */
  function resizeObject(obj) {
    try {
      var svgDoc = obj.contentDocument;
      if (!svgDoc) return;
      var svg = svgDoc.querySelector("svg");
      if (!svg) return;
      var h = svg.getBoundingClientRect().height;
      if (h > 0) {
        obj.style.height = h + "px";
      }
    } catch (_) {}
  }

  /* ---- Init: poll until SVG is ready, then resize + theme ---- */
  function initObject(obj) {
    if (obj.dataset.chrononInitialized === "true") {
      return;
    }
    obj.dataset.chrononInitialized = "true";

    var attempts = 0;
    var maxAttempts = 40; /* ~4 s at 100 ms intervals */

    function poll() {
      attempts++;
      try {
        var svgDoc = obj.contentDocument;
        var svg = svgDoc && svgDoc.querySelector("svg");
        if (svg && svg.getBoundingClientRect().height > 0) {
          applyTheme(svgDoc);
          resizeObject(obj);
          return;
        }
      } catch (_) {}
      if (attempts < maxAttempts) {
        setTimeout(poll, 100);
      }
    }

    if (obj.contentDocument && obj.contentDocument.readyState === "complete") {
      poll();
    } else {
      obj.addEventListener("load", function () { poll(); });
    }
  }

  function initAll() {
    forEachEmbed(function (obj) { initObject(obj); });
  }

  function observeThemeToggle() {
    if (!document.body || document.body.dataset.chrononThemeObserved === "true") {
      return;
    }
    document.body.dataset.chrononThemeObserved = "true";

    var observer = new MutationObserver(function () { applyThemeAll(); });
    observer.observe(document.body, {
      attributes: true,
      attributeFilter: [THEME_ATTR],
    });
  }

  /* ---- Debounced resize ---- */
  var resizeTimer;
  window.addEventListener("resize", function () {
    clearTimeout(resizeTimer);
    resizeTimer = setTimeout(function () {
      forEachEmbed(function (obj) { resizeObject(obj); });
    }, 150);
  });

  /* ---- SPA navigation ---- */
  if (typeof document$ !== "undefined") {
    document$.subscribe(function () {
      observeThemeToggle();
      initAll();
    });
  } else if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", function () {
      observeThemeToggle();
      initAll();
    });
  } else {
    observeThemeToggle();
    initAll();
  }
})();
