(() => {
  const scriptEl = document.currentScript;
  const scope = typeof __md_scope !== "undefined" && __md_scope instanceof URL
    ? __md_scope
    : scriptEl
      ? new URL("..", scriptEl.src)
      : new URL(".", window.location.href);

  const SUMMARY_PATH = new URL("data/profiler-summary.json", scope).toString();
  const SCATTER_PATH = new URL("data/profiler-scatter.json", scope).toString();

  const CHART_WIDTH = 760;
  const CHART_MARGIN = { l: 62, r: 60, t: 24, b: 48 };

  let plotCounter = 0;
  let benchmarkDataPromise = null;

  const fmtTick = (v) => {
    if (v >= 1e6) return `${(v / 1e6).toFixed(0)}M`;
    if (v >= 1e3) return `${(v / 1e3).toFixed(0)}k`;
    return `${v}`;
  };

  const powersOf10 = (min, max) => {
    if (!Number.isFinite(min) || !Number.isFinite(max) || min <= 0 || max <= 0 || min > max) {
      return [];
    }
    const ticks = [];
    let power = Math.floor(Math.log10(min));
    while (Math.pow(10, power) <= max * 1.01) {
      const value = Math.pow(10, power);
      if (value >= min * 0.99) ticks.push(value);
      power += 1;
    }
    return ticks;
  };

  const normalizeSeries = (points, key) =>
    (points || [])
      .map((point) => ({
        rate: Number(point.rate),
        [key]: Number(point[key]),
      }))
      .filter((point) => Number.isFinite(point.rate) && Number.isFinite(point[key]) && point.rate > 0)
      .sort((a, b) => a.rate - b.rate);

  const getToolSeries = (scatterMode, tool, key) => normalizeSeries(scatterMode?.[tool]?.[key], key);

  const createLogScale = (min, max, startPx, sizePx) => {
    const safeMin = Math.max(min, 1);
    const safeMax = Math.max(max, safeMin);
    const denom = Math.log10(safeMax) - Math.log10(safeMin) || 1;
    return (value) => startPx + ((Math.log10(Math.max(value, safeMin)) - Math.log10(safeMin)) / denom) * sizePx;
  };

  const svgPath = (points, xFn, yFn, valueKey) => {
    if (points.length < 2) return "";
    return points
      .map((point, index) => `${index === 0 ? "M" : "L"} ${xFn(point.rate).toFixed(2)} ${yFn(point[valueKey]).toFixed(2)}`)
      .join(" ");
  };

  const svgDots = (points, className, xFn, yFn, valueKey, radius) =>
    points
      .map((point) => `<circle class="${className}" cx="${xFn(point.rate).toFixed(2)}" cy="${yFn(point[valueKey]).toFixed(2)}" r="${radius}"></circle>`)
      .join("");

  const svgGrid = (xTicks, yTicks, xFn, yFn, margins, plotWidth, plotHeight, svgHeight, yLabelFormatter) => {
    let svg = "";
    xTicks.forEach((tick) => {
      const x = xFn(tick).toFixed(2);
      svg += `<line x1="${x}" y1="${margins.t}" x2="${x}" y2="${margins.t + plotHeight}" stroke="rgba(148,163,184,.18)" stroke-dasharray="3 4"/>`;
      svg += `<text x="${x}" y="${svgHeight - 10}" text-anchor="middle" font-size="11" fill="currentColor" opacity="0.6">${fmtTick(tick)}</text>`;
    });
    yTicks.forEach((tick) => {
      const y = yFn(tick).toFixed(2);
      svg += `<line x1="${margins.l}" y1="${y}" x2="${margins.l + plotWidth}" y2="${y}" stroke="rgba(148,163,184,.18)" stroke-dasharray="3 4"/>`;
      svg += `<text x="${margins.l - 8}" y="${(Number(y) + 4).toFixed(2)}" text-anchor="end" font-size="11" fill="currentColor" opacity="0.6">${yLabelFormatter(tick)}</text>`;
    });
    svg += `<line x1="${margins.l}" y1="${margins.t + plotHeight}" x2="${margins.l + plotWidth}" y2="${margins.t + plotHeight}" stroke="rgba(148,163,184,.5)"/>`;
    svg += `<line x1="${margins.l}" y1="${margins.t}" x2="${margins.l}" y2="${margins.t + plotHeight}" stroke="rgba(148,163,184,.5)"/>`;
    return svg;
  };

  const inlineLabel = (points, xFn, yFn, valueKey, label, className, position) => {
    if (points.length < 3) return "";
    let index = Math.floor(points.length / 2);
    if (position === "start") index = Math.min(2, points.length - 1);
    if (position === "end") index = Math.max(points.length - 6, Math.floor(points.length * 0.7));

    const point = points[index];
    const x = xFn(point.rate);
    const y = yFn(point[valueKey]);
    return `<text class="${className}" x="${(x + 4).toFixed(2)}" y="${(y - 10).toFixed(2)}" font-size="11.5" font-weight="700">${label}</text>`;
  };

  const renderHeroMetrics = (shell) => {
    const container = shell.querySelector("[data-hero-metrics]");
    if (!container) return;
    container.innerHTML = "";
  };

  const renderAchievedPlot = (scatterMode) => {
    const chrononPoints = getToolSeries(scatterMode, "chronon", "achieved");
    const pyspyPoints = getToolSeries(scatterMode, "py-spy", "achieved");
    const allPoints = [...chrononPoints, ...pyspyPoints];
    if (!allPoints.length) return "<div class='hero-loading'>No data.</div>";

    const xMin = Math.min(...allPoints.map((point) => point.rate));
    const xMax = Math.max(...allPoints.map((point) => point.rate));
    const yMin = Math.max(1, Math.min(...allPoints.map((point) => point.achieved)));
    const yMax = Math.max(...allPoints.map((point) => point.achieved), xMax);

    const height = 340;
    const plotWidth = CHART_WIDTH - CHART_MARGIN.l - CHART_MARGIN.r;
    const plotHeight = height - CHART_MARGIN.t - CHART_MARGIN.b;
    const x = createLogScale(xMin, xMax, CHART_MARGIN.l, plotWidth);
    const y = (value) => CHART_MARGIN.t + (1 - (Math.log10(Math.max(value, yMin)) - Math.log10(yMin)) / (Math.log10(yMax) - Math.log10(yMin) || 1)) * plotHeight;

    const chrononPath = svgPath(chrononPoints, x, y, "achieved");
    const pyspyPath = svgPath(pyspyPoints, x, y, "achieved");

    const idealMin = Math.max(xMin, yMin);
    const idealMax = Math.min(xMax, yMax);
    const idealPath = idealMin < idealMax
      ? `M ${x(idealMin).toFixed(2)} ${y(idealMin).toFixed(2)} L ${x(idealMax).toFixed(2)} ${y(idealMax).toFixed(2)}`
      : "";

    const gapGradientId = `gap-grad-${plotCounter++}`;
    let areaFill = "";
    if (chrononPoints.length > 2 && pyspyPoints.length > 2) {
      const top = chrononPoints.map((point) => `${x(point.rate).toFixed(2)},${y(point.achieved).toFixed(2)}`).join(" ");
      const bottom = [...pyspyPoints].reverse().map((point) => `${x(point.rate).toFixed(2)},${y(point.achieved).toFixed(2)}`).join(" ");
      areaFill = `<polygon class="plot-area-gap" fill="url(#${gapGradientId})" points="${top} ${bottom}"/>`;
    }

    const grid = svgGrid(
      powersOf10(xMin, xMax),
      powersOf10(yMin, yMax),
      x,
      y,
      CHART_MARGIN,
      plotWidth,
      plotHeight,
      height,
      fmtTick
    );

    return `
      <div class="comparison-plot-title">Achieved vs Target Sample Rate</div>
      <div class="comparison-plot-subtitle">higher is better</div>
      <svg viewBox="0 0 ${CHART_WIDTH} ${height}" role="img" aria-label="Achieved rate vs target rate">
        <defs>
          <linearGradient id="${gapGradientId}" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stop-color="#c9a84c" stop-opacity="0.22"/>
            <stop offset="100%" stop-color="#c9a84c" stop-opacity="0.04"/>
          </linearGradient>
        </defs>
        ${grid}
        <text class="plot-axis-label" x="${CHART_MARGIN.l + plotWidth / 2}" y="${height}" text-anchor="middle" font-size="11.5" fill="currentColor" opacity="0.45">Target Rate (Hz)</text>
        <text class="plot-axis-label" x="14" y="${CHART_MARGIN.t + plotHeight / 2}" text-anchor="middle" font-size="11.5" fill="currentColor" opacity="0.45" transform="rotate(-90 14 ${CHART_MARGIN.t + plotHeight / 2})">Achieved Rate (Hz)</text>
        ${idealPath ? `<path class="plot-line plot-line--ideal" d="${idealPath}"/>` : ""}
        ${areaFill}
        ${chrononPath ? `<path class="plot-line plot-line--chronon" d="${chrononPath}"/>` : ""}
        ${pyspyPath ? `<path class="plot-line plot-line--pyspy" d="${pyspyPath}"/>` : ""}
        ${svgDots(chrononPoints, "plot-dot plot-dot--chronon", x, y, "achieved", 2.8)}
        ${svgDots(pyspyPoints, "plot-dot plot-dot--pyspy", x, y, "achieved", 2.8)}
        ${inlineLabel(chrononPoints, x, y, "achieved", "Chronon", "plot-label plot-label--chronon", "end")}
        ${inlineLabel(pyspyPoints, x, y, "achieved", "py-spy", "plot-label plot-label--pyspy", "mid")}
      </svg>
      <div class="plot-legend">
        <span class="chronon"><i></i>Chronon</span>
        <span class="pyspy"><i></i>py-spy</span>
        <span class="ideal"><i></i>Ideal (y = x)</span>
      </div>`;
  };

  const renderOverheadPlot = (scatterMode) => {
    const chrononPoints = getToolSeries(scatterMode, "chronon", "overhead");
    const pyspyPoints = getToolSeries(scatterMode, "py-spy", "overhead");
    const allPoints = [...chrononPoints, ...pyspyPoints];
    if (!allPoints.length) return "";

    const xMin = Math.min(...allPoints.map((point) => point.rate));
    const xMax = Math.max(...allPoints.map((point) => point.rate));
    const yMax = Math.max(...allPoints.map((point) => point.overhead)) * 1.08;

    const height = 300;
    const plotWidth = CHART_WIDTH - CHART_MARGIN.l - CHART_MARGIN.r;
    const plotHeight = height - CHART_MARGIN.t - CHART_MARGIN.b;
    const x = createLogScale(xMin, xMax, CHART_MARGIN.l, plotWidth);
    const y = (value) => CHART_MARGIN.t + (1 - value / yMax) * plotHeight;

    const chrononPath = svgPath(chrononPoints, x, y, "overhead");
    const pyspyPath = svgPath(pyspyPoints, x, y, "overhead");

    const yStep = yMax > 3000 ? 500 : yMax > 1000 ? 250 : yMax > 500 ? 100 : yMax > 200 ? 50 : 10;
    const yTicks = [];
    for (let value = 0; value <= yMax; value += yStep) yTicks.push(value);

    const grid = svgGrid(
      powersOf10(xMin, xMax),
      yTicks,
      x,
      y,
      CHART_MARGIN,
      plotWidth,
      plotHeight,
      height,
      (value) => `${value}%`
    );

    return `
      <div class="comparison-plot-title">Profiling Overhead vs Target Rate</div>
      <div class="comparison-plot-subtitle">lower is better</div>
      <svg viewBox="0 0 ${CHART_WIDTH} ${height}" role="img" aria-label="Profiling overhead vs target rate">
        ${grid}
        <text class="plot-axis-label" x="${CHART_MARGIN.l + plotWidth / 2}" y="${height}" text-anchor="middle" font-size="11.5" fill="currentColor" opacity="0.45">Target Rate (Hz)</text>
        <text class="plot-axis-label" x="14" y="${CHART_MARGIN.t + plotHeight / 2}" text-anchor="middle" font-size="11.5" fill="currentColor" opacity="0.45" transform="rotate(-90 14 ${CHART_MARGIN.t + plotHeight / 2})">Overhead (%)</text>
        ${chrononPath ? `<path class="plot-line plot-line--chronon" d="${chrononPath}"/>` : ""}
        ${pyspyPath ? `<path class="plot-line plot-line--pyspy" d="${pyspyPath}"/>` : ""}
        ${svgDots(chrononPoints, "plot-dot plot-dot--chronon", x, y, "overhead", 2.8)}
        ${svgDots(pyspyPoints, "plot-dot plot-dot--pyspy", x, y, "overhead", 2.8)}
        ${inlineLabel(chrononPoints, x, y, "overhead", "Chronon", "plot-label plot-label--chronon", "mid")}
        ${inlineLabel(pyspyPoints, x, y, "overhead", "py-spy", "plot-label plot-label--pyspy", "mid")}
      </svg>
      <div class="plot-legend">
        <span class="chronon"><i></i>Chronon</span>
        <span class="pyspy"><i></i>py-spy</span>
      </div>`;
  };

  const renderPlots = (shell, scatterMode) => {
    const container = shell.querySelector("[data-compare-plot]");
    if (!container) return;

    const plotType = (shell.dataset.plotType || "").trim();
    const renderByType = {
      achieved: () => renderAchievedPlot(scatterMode),
      overhead: () => renderOverheadPlot(scatterMode),
      both: () => renderAchievedPlot(scatterMode) + renderOverheadPlot(scatterMode),
    };
    container.innerHTML = (renderByType[plotType] || renderByType.both)();
  };

  const loadBenchmarkData = async () => {
    if (benchmarkDataPromise) return benchmarkDataPromise;

    benchmarkDataPromise = (async () => {
      const [summaryResp, scatterResp] = await Promise.all([fetch(SUMMARY_PATH), fetch(SCATTER_PATH)]);
      if (!summaryResp.ok) throw new Error(`Failed to load ${SUMMARY_PATH}`);
      const data = await summaryResp.json();
      const scatter = scatterResp.ok ? await scatterResp.json() : null;
      return { data, scatter };
    })().catch((error) => {
      benchmarkDataPromise = null;
      throw error;
    });

    return benchmarkDataPromise;
  };

  const initShell = async (shell) => {
    try {
      const { data, scatter } = await loadBenchmarkData();
      const titleEl = shell.querySelector("[data-summary-title]");
      const subtitleEl = shell.querySelector("[data-summary-subtitle]");
      const modes = data.modes || {};
      const fixedMode = (shell.dataset.mode || "").trim();
      const hasFixedMode = fixedMode.length > 0;

      if (!hasFixedMode) {
        if (titleEl && data.headline?.title) titleEl.textContent = data.headline.title;
        if (subtitleEl) subtitleEl.textContent = "How fast can each profiler actually sample? Higher is better.";
      }

      const pickMode = (mode) => {
        const summary = modes[mode] || Object.values(modes)[0];
        if (!summary) return;
        const scatterMode = scatter?.modes?.[mode];
        renderHeroMetrics(shell);
        renderPlots(shell, scatterMode);
      };

      const buttons = shell.querySelectorAll(".comparison-btn[data-mode]");
      if (!hasFixedMode && buttons.length > 0) {
        buttons.forEach((button) => {
          button.addEventListener("click", () => {
            buttons.forEach((candidate) => candidate.classList.remove("is-active"));
            button.classList.add("is-active");
            pickMode(button.dataset.mode || "normal");
          });
        });
      }

      if (hasFixedMode) {
        pickMode(fixedMode);
      } else {
        const active = shell.querySelector(".comparison-btn.is-active[data-mode]");
        pickMode((active && active.dataset.mode) || "normal");
      }
    } catch (error) {
      const message = `Benchmark data unavailable: ${error instanceof Error ? error.message : String(error)}`;
      const metrics = shell.querySelector("[data-hero-metrics]");
      if (metrics) metrics.innerHTML = `<div class="hero-loading">${message}</div>`;
      const plot = shell.querySelector("[data-compare-plot]");
      if (plot) plot.innerHTML = "";
      const subtitleEl = shell.querySelector("[data-summary-subtitle]");
      if (subtitleEl) subtitleEl.textContent = message;
    }
  };

  const init = () => {
    document.querySelectorAll("[data-comparison-shell]").forEach((shell) => initShell(shell));
  };

  if (typeof document$ !== "undefined") {
    document$.subscribe(() => init());
  } else if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
