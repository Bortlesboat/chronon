"""
Heatmap visualization for profile results.

Renders source code with line-by-line timing information
using a heat gradient color scheme. Supports self vs cumulative time display
and optional bytecode opcode display with collapsible panels.
"""

import html
import json
import opcode as opcode_module
import uuid
from pathlib import Path
from typing import Any, TYPE_CHECKING, Iterable, TypeAlias, TypedDict, cast

if TYPE_CHECKING:
    from chronon.types import CollapsedStack, Profile

OpcodeNames: TypeAlias = dict[int, str]
OpcodeDeopt: TypeAlias = dict[int, int]
OpcodeMapping: TypeAlias = dict[str, OpcodeNames | OpcodeDeopt]


class OpcodeRow(TypedDict):
    count: int
    positions: dict[str, int]


LineTimeByLine: TypeAlias = dict[int, int]
LineOpcodeRows: TypeAlias = dict[int, dict[int, OpcodeRow]]
FlamegraphNode: TypeAlias = dict[str, Any]
FlamegraphChildren: TypeAlias = dict[str, FlamegraphNode]

# Cache for static assets
_STATIC_CACHE: dict[str, str] = {}


def _get_static_dir() -> Path:
    """Get the path to the static assets directory."""
    return Path(__file__).parent / "static"


def _load_static_file(filename: str) -> str:
    """Load a static file, with caching."""
    if filename not in _STATIC_CACHE:
        path = _get_static_dir() / filename
        _STATIC_CACHE[filename] = path.read_text(encoding="utf-8")
    return _STATIC_CACHE[filename]


def _get_opcode_mapping() -> OpcodeMapping:
    """Get opcode name and deopt mappings for JavaScript consumption.

    Uses Python's opcode module to get accurate names including
    specialized opcodes (Python 3.11+).

    Returns:
        A dict with keys:
        - 'names': Dict mapping opcode numbers to opcode names
        - 'deopt': Dict mapping specialized opcode numbers to base opcode numbers
    """
    # Build opcode name mapping
    names = dict(enumerate(opcode_module.opname))

    # Add specialized opcodes if available (Python 3.11+)
    if hasattr(opcode_module, "_specialized_opmap"):
        for name, op in opcode_module._specialized_opmap.items():
            names[op] = name

    # Build deopt mapping for specialized opcodes
    deopt: OpcodeDeopt = {}
    if hasattr(opcode_module, "_specializations") and hasattr(
        opcode_module, "_specialized_opmap"
    ):
        for base_name, variant_names in opcode_module._specializations.items():
            base_opcode = opcode_module.opmap.get(base_name)
            if base_opcode is not None:
                for variant_name in variant_names:
                    variant_opcode = opcode_module._specialized_opmap.get(variant_name)
                    if variant_opcode is not None:
                        deopt[variant_opcode] = base_opcode

    return {"names": names, "deopt": deopt}


def _get_heat_color(percentage: float) -> str:
    """
    Convert percentage (0-100) to heat color.

    Color gradient:
    - 0%: light gray (#f8f8f8)
    - <1%: very light yellow
    - 1-5%: light yellow
    - 5-15%: yellow
    - 15-30%: orange
    - 30-50%: red-orange
    - 50%+: deep red
    """
    if percentage < 0.1:
        return "#f8f8f8"  # Almost white - negligible
    elif percentage < 1:
        return "#ffffd4"  # Very light yellow
    elif percentage < 5:
        return "#fff3b0"  # Light yellow
    elif percentage < 15:
        return "#ffe066"  # Yellow
    elif percentage < 30:
        return "#ffb347"  # Orange
    elif percentage < 50:
        return "#ff7043"  # Red-orange
    else:
        return "#ef5350"  # Red


def _format_percentage(pct: float) -> tuple[str, str]:
    """Format percentage with appropriate CSS class.

    Returns:
        Tuple of (display_text, css_class)
    """
    if pct < 0.1:
        return ("", "pct-low")
    pct_str = f"{pct:.1f}%"
    if pct > 30:
        return (pct_str, "pct-critical")
    elif pct > 10:
        return (pct_str, "pct-high")
    elif pct > 5:
        return (pct_str, "pct-medium")
    else:
        return (pct_str, "pct-low")


def _format_time(microseconds: int) -> str:
    """Format time in human-readable units."""
    if microseconds < 1000:
        return f"{microseconds}us"
    elif microseconds < 1_000_000:
        return f"{microseconds / 1000:.1f}ms"
    else:
        return f"{microseconds / 1_000_000:.2f}s"


def _generate_flamegraph_data(stacks: Iterable["CollapsedStack"]) -> FlamegraphNode:
    """
    Convert collapsed stacks to hierarchical data for d3-flame-graph.

    Args:
        stacks: List of collapsed stack rows (`stack`, `count`).

    Returns:
        Hierarchical data structure for d3-flame-graph.
    """
    # Build a tree structure
    root: FlamegraphNode = {"name": "all", "value": 0, "children": {}}

    for row in stacks:
        parts = row.stack.split(";")
        count = row.count
        current = root

        for part in parts:
            children = cast(FlamegraphChildren, current["children"])
            if part not in children:
                children[part] = {"name": part, "value": 0, "children": {}}
            current = children[part]
            current["value"] += count

        root["value"] += count

    def convert_children(node: FlamegraphNode) -> FlamegraphNode:
        children_map = cast(FlamegraphChildren, node["children"])
        children_list = [convert_children(child) for child in children_map.values()]

        result: FlamegraphNode = {"name": node["name"], "value": node["value"]}
        if children_list:
            result["children"] = children_list
        return result

    return convert_children(root)


def _generate_styles() -> str:
    """Generate CSS styles for the heatmap visualization."""
    css = _load_static_file("heatmap.css")
    return f"<style>\n{css}\n</style>"


def _generate_scripts(
    opcode_names_json: str, opcode_deopt_json: str, widget_id: str
) -> str:
    """Generate JavaScript for the heatmap widget."""
    js = _load_static_file("heatmap.js")
    init_call = f"chrononInit('{widget_id}', {opcode_names_json}, {opcode_deopt_json});"
    return f"<script>\n{js}\n{init_call}\n</script>"


def render_heatmap_html(
    source_code: str,
    profile: "Profile",
    source_file: str,
    *,
    anchor_source_file: str | None = None,
    thread_id: int | None = None,
) -> str:
    """
    Render source code as HTML with heatmap coloring.

    Args:
        source_code: The original source code string.
        profile: Profile object from read_profile().
        source_file: Path to the source file (for matching frames).

    Returns:
        HTML string for display in Jupyter.
    """
    heatmap_data = profile._heatmap_data(
        source_file,
        anchor_source_file=anchor_source_file,
        thread_id=thread_id,
    )
    cumulative_file_times = heatmap_data.cumulative_line_times
    self_file_times = heatmap_data.self_line_times
    opcode_stats = heatmap_data.opcode_stats
    runtime_stats = heatmap_data.runtime_stats
    stacks = heatmap_data.collapsed_stacks
    line_opcodes: LineOpcodeRows = {}
    for stat in opcode_stats:
        opcode_rows = line_opcodes.setdefault(stat.line, {})
        opcode_rows[stat.opcode] = {
            "count": stat.count,
            "positions": {
                f"{position.column},{position.end_column}": position.count
                for position in stat.positions
            },
        }
    has_opcodes = profile.has_opcodes()

    # Calculate totals (guard against zero to avoid division errors)
    cumulative_total = (
        sum(cumulative_file_times.values()) if cumulative_file_times else 0
    )
    self_total = sum(self_file_times.values()) if self_file_times else 0

    # Get opcode mapping for specialization detection (needed for inline highlights)
    opcode_mapping = _get_opcode_mapping()

    # Split source into lines
    lines = source_code.split("\n")

    # Generate unique ID for this profile widget
    widget_id = f"chronon-{uuid.uuid4().hex[:8]}"

    flamegraph_data = _generate_flamegraph_data(stacks)
    flamegraph_json = json.dumps(flamegraph_data)
    total = runtime_stats.total_samples or 1
    gil_held = runtime_stats.gil_held
    gil_requested = runtime_stats.gil_requested
    has_exception = runtime_stats.has_exception
    gc_samples = runtime_stats.gc_samples

    # GIL stats - always available
    gil_held_pct = gil_held / total * 100
    gil_released_pct = 100 - gil_held_pct

    # GIL requested (waiting for GIL) - available in 3.15
    gil_requested_pct = gil_requested / total * 100
    # Show GIL Wait bar for Python 3.15 (when gil_requested offset is available)
    is_python_315_plus = (
        profile.python_version[1] >= 15 or profile.python_version[0] > 3
    )

    # Exception stats - available in 3.15
    exc_pct = has_exception / total * 100

    # GC stats - always available
    gc_pct = gc_samples / total * 100

    # Build HTML
    html_parts = [_generate_styles()]

    html_parts.append(f'<div class="chronon-profile" id="{widget_id}">')

    # Tab navigation
    html_parts.append(f"""
    <div class="tab-nav">
        <button class="tab-btn active" data-tab="heatmap" onclick="chrononSwitchTab('{widget_id}', 'heatmap')">Heatmap</button>
        <button class="tab-btn" data-tab="flamegraph" onclick="chrononSwitchTab('{widget_id}', 'flamegraph')">Flamegraph</button>
    </div>
    """)

    # Start heatmap tab content
    html_parts.append('<div class="tab-content active" data-tab="heatmap">')

    # Toolbar with toggle
    bytecode_btn = ""
    spec_btn = ""
    if has_opcodes:
        bytecode_btn = """
            <button class="bytecode-expand-all" id="toggle-all-bytecode" onclick="chrononToggleAllBytecode('{}')">
                <span class="expand-icon">▶</span> Bytecode
            </button>
        """.format(widget_id)
        spec_btn = f'<button class="toggle-btn" data-mode="spec" onclick="chrononToggle(\'{widget_id}\', \'spec\')">Specialization</button>'

    # Build runtime stats HTML with progress bars
    def stat_bar(label: str, pct: float, color_class: str, title: str) -> str:
        width = min(100, max(0, pct))
        return f'''<div class="stat-bar {color_class}" title="{title}">
            <span class="stat-bar-label">{label}</span>
            <div class="stat-bar-track"><div class="stat-bar-fill" style="width: {width}%;"></div></div>
            <span class="stat-bar-value">{pct:.1f}%</span>
        </div>'''

    runtime_stats_html = '<div class="runtime-stats">'
    # GIL Held - always show
    runtime_stats_html += stat_bar(
        "GIL Held", gil_held_pct, "stat-bar--gil", "% of samples with GIL held"
    )
    # GIL Released - always show (inverse of GIL Held)
    runtime_stats_html += stat_bar(
        "GIL Free", gil_released_pct, "stat-bar--gil-free", "% of samples without GIL"
    )
    # GIL Requested (Waiting) - show for Python 3.15
    if is_python_315_plus:
        runtime_stats_html += stat_bar(
            "GIL Wait",
            gil_requested_pct,
            "stat-bar--gil-wait",
            "% of samples waiting for GIL",
        )
    # GC - always show
    runtime_stats_html += stat_bar("GC", gc_pct, "stat-bar--gc", "% of samples in GC")
    # Exception - always show (available in 3.15)
    runtime_stats_html += stat_bar(
        "EXC", exc_pct, "stat-bar--exc", "% of samples with exception"
    )
    runtime_stats_html += "</div>"

    html_parts.append(f"""
    <div class="toolbar">
        <div class="toolbar-row">
            <span class="toolbar-title">Profile</span>
            <span class="toolbar-stats">
                Samples: <strong>{profile.sample_count}</strong> |
                Interval: <strong>{profile.sample_interval_us}us</strong> |
                Cumulative: <strong>{_format_time(cumulative_total)}</strong> |
                Self: <strong>{_format_time(self_total)}</strong>
            </span>
            <div class="toolbar-controls">
                <div class="toggle-group">
                    <button class="toggle-btn active" data-mode="cumulative" onclick="chrononToggle('{widget_id}', 'cumulative')">Cumulative</button>
                    <button class="toggle-btn" data-mode="self" onclick="chrononToggle('{widget_id}', 'self')">Self</button>
                    {spec_btn}
                </div>
                {bytecode_btn}
            </div>
        </div>
        {runtime_stats_html}
    </div>
    """)

    html_parts.append('<div class="code-container">')

    for lineno, line_content in enumerate(lines, start=1):
        # Cumulative data
        cum_time = cumulative_file_times.get(lineno, 0)
        cum_pct = (cum_time / cumulative_total * 100) if cumulative_total > 0 else 0

        # Self data
        self_time = self_file_times.get(lineno, 0)
        self_pct = (self_time / self_total * 100) if self_total > 0 else 0

        # Use cumulative for initial display
        bg_color = _get_heat_color(cum_pct)
        self_bg_color = _get_heat_color(self_pct)

        # Format percentage display
        cum_pct_display, cum_pct_class = _format_percentage(cum_pct)
        self_pct_display, self_pct_class = _format_percentage(self_pct)

        # Time display
        cum_time_display = _format_time(cum_time) if cum_time > 0 else ""
        self_time_display = _format_time(self_time) if self_time > 0 else ""

        # Hot line styling
        hot_class = "hot" if cum_pct > 10 or self_pct > 10 else ""

        # Bar width (max 60px)
        cum_bar_width = min(60, int(cum_pct * 0.6)) if cum_pct > 0 else 0
        self_bar_width = min(60, int(self_pct * 0.6)) if self_pct > 0 else 0

        cum_bar_color = _get_heat_color(cum_pct) if cum_pct > 0 else "transparent"
        self_bar_color = _get_heat_color(self_pct) if self_pct > 0 else "transparent"

        # Check if this line has opcodes
        has_line_opcodes = lineno in line_opcodes
        opcodes_json = ""
        bytecode_toggle_html = '<span class="bytecode-spacer"></span>'

        # Escape HTML in code (no inline highlights by default - only in Specialization mode via JS)
        escaped_code = html.escape(line_content) if line_content else "&nbsp;"

        # Build specialization-highlighted version for JS to use
        spec_highlighted_code = ""
        if has_line_opcodes and line_content:
            # Collect all highlights: [(col, end_col, is_specialized, count)]
            highlights = []
            for opcode, data in line_opcodes[lineno].items():
                is_specialized = opcode in opcode_mapping["deopt"]
                for pos_key, count in data["positions"].items():
                    # pos_key is "col,end_col" string from Rust
                    col, end_col = map(int, pos_key.split(","))
                    if col >= 0 and end_col > col:
                        highlights.append((col, end_col, is_specialized, count))

            if highlights:
                highlights.sort(key=lambda x: (x[0], -x[1]))
                chars = list(line_content)
                result_parts = []
                i = 0
                while i < len(chars):
                    found_highlight = None
                    for h in highlights:
                        if h[0] == i and h[1] <= len(chars):
                            found_highlight = h
                            break
                    if found_highlight:
                        col, end_col, is_spec, _ = found_highlight
                        span_class = (
                            "code-highlight specialized"
                            if is_spec
                            else "code-highlight"
                        )
                        span_text = html.escape("".join(chars[col:end_col]))
                        result_parts.append(
                            f'<span class="{span_class}">{span_text}</span>'
                        )
                        i = end_col
                    else:
                        result_parts.append(html.escape(chars[i]))
                        i += 1
                spec_highlighted_code = "".join(result_parts)

        if has_line_opcodes:
            # Data from Rust is already in correct format: opcode -> {count, positions: {"col,end_col": count}}
            serializable_opcodes = {}
            for opcode, data in line_opcodes[lineno].items():
                serializable_opcodes[str(opcode)] = {
                    "count": data["count"],
                    "positions": data[
                        "positions"
                    ],  # Already in string format from Rust
                }
            # quote=True escapes " as &quot; so JSON can be safely embedded in HTML attributes
            opcodes_json = html.escape(json.dumps(serializable_opcodes), quote=True)
            bytecode_toggle_html = f'<button class="bytecode-toggle" onclick="chrononToggleBytecode(this)" data-lineno="{lineno}"><span class="toggle-icon">▶</span></button>'

        # Escape the spec_highlighted_code for use in data attribute
        spec_code_escaped = (
            html.escape(spec_highlighted_code, quote=True)
            if spec_highlighted_code
            else ""
        )

        # Store both datasets as data attributes for JavaScript toggle
        html_parts.append(
            f'<div class="line-wrapper">'
            f'<div class="line {hot_class}" '
            f'style="background-color: {bg_color};" '
            f'data-cum-bg="{bg_color}" data-self-bg="{self_bg_color}" '
            f'data-cum-pct="{cum_pct_display}" data-self-pct="{self_pct_display}" '
            f'data-cum-pct-class="{cum_pct_class}" data-self-pct-class="{self_pct_class}" '
            f'data-cum-time="{cum_time_display}" data-self-time="{self_time_display}" '
            f'data-cum-bar-width="{cum_bar_width}" data-self-bar-width="{self_bar_width}" '
            f'data-cum-bar-color="{cum_bar_color}" data-self-bar-color="{self_bar_color}" '
            f'data-opcodes="{opcodes_json}" data-lineno="{lineno}" '
            f'data-plain-code="{html.escape(escaped_code, quote=True)}" '
            f'data-spec-code="{spec_code_escaped}">'
            f'  <span class="lineno">{lineno}</span>'
            f"  {bytecode_toggle_html}"
            f'  <span class="bar"><div class="bar-fill" style="width: {cum_bar_width}px; background: {cum_bar_color};"></div></span>'
            f'  <span class="pct {cum_pct_class}">{cum_pct_display}</span>'
            f'  <span class="time">{cum_time_display}</span>'
            f'  <span class="code">{escaped_code}</span>'
            f"</div>"
            f'<div class="bytecode-panel" data-lineno="{lineno}"></div>'
            f"</div>"
        )

    html_parts.append("</div>")  # code-container

    # Legend
    html_parts.append("""
    <div class="legend">
        <span class="legend-item"><span class="legend-color" style="background: #f8f8f8;"></span> &lt;1%</span>
        <span class="legend-item"><span class="legend-color" style="background: #ffe066;"></span> 5-15%</span>
        <span class="legend-item"><span class="legend-color" style="background: #ffb347;"></span> 15-30%</span>
        <span class="legend-item"><span class="legend-color" style="background: #ff7043;"></span> 30-50%</span>
        <span class="legend-item"><span class="legend-color" style="background: #ef5350;"></span> &gt;50%</span>
    </div>
    """)

    html_parts.append("</div>")  # heatmap tab-content

    # Flamegraph tab content
    flamegraph_container_id = f"{widget_id}-flamegraph"
    html_parts.append(f'''
    <div class="tab-content" data-tab="flamegraph">
        <div class="flamegraph-toolbar">
            <button onclick="chrononResetFlamegraph('{widget_id}')">Reset Zoom</button>
            <button class="flamegraph-invert-btn" id="{widget_id}-invert-btn" onclick="chrononToggleInvert('{widget_id}')">
                <span class="invert-icon">⇅</span> Invert
            </button>
            <input type="text" class="flamegraph-search" placeholder="Search functions..."
                   onkeyup="chrononSearchFlamegraph('{widget_id}', this.value)">
            <span class="flamegraph-info">Click to zoom · Invert shows callers instead of callees</span>
        </div>
        <div class="flamegraph-container" id="{flamegraph_container_id}"></div>
    </div>
    ''')

    html_parts.append("</div>")  # chronon-profile

    # Generate opcode mapping for JavaScript
    opcode_names_json = json.dumps(
        {str(k): v for k, v in opcode_mapping["names"].items()}
    )
    opcode_deopt_json = json.dumps(
        {str(k): v for k, v in opcode_mapping["deopt"].items()}
    )

    # Add JavaScript from external file
    html_parts.append(
        _generate_scripts(opcode_names_json, opcode_deopt_json, widget_id)
    )

    # Add d3-flame-graph library and initialization
    html_parts.append(f"""
    <script src="https://d3js.org/d3.v7.min.js"></script>
    <script src="https://cdn.jsdelivr.net/npm/d3-flame-graph@4.1.3/dist/d3-flamegraph.min.js"></script>
    <link rel="stylesheet" type="text/css" href="https://cdn.jsdelivr.net/npm/d3-flame-graph@4.1.3/dist/d3-flamegraph.css">
    <script>
    (function() {{
        var chrononFlamegraphs = window.chrononFlamegraphs || {{}};
        window.chrononFlamegraphs = chrononFlamegraphs;

        // Custom color palette - warm tones for hot code paths
        var colorPalette_{widget_id.replace("-", "")} = [
            '#4a90d9', '#5b9bd5', '#6ba6d1', '#7bb1cd', '#8bbcc9',  // blues
            '#9cc7c5', '#acd2c1', '#bcddbd', '#cce8b9', '#dcf3b5',  // teals to greens
            '#ffe066', '#ffcc66', '#ffb366', '#ff9966', '#ff8066',  // yellows to oranges
            '#ff6666', '#ff5c5c', '#ff5252', '#ef5350', '#e53935'   // reds
        ];

        function colorMapper_{widget_id.replace("-", "")}(d, originalColor) {{
            // Use depth-based coloring with some randomness for visual distinction
            var depth = d.depth || 0;
            var hash = 0;
            var name = d.data ? d.data.name : (d.name || '');
            for (var i = 0; i < name.length; i++) {{
                hash = ((hash << 5) - hash) + name.charCodeAt(i);
                hash = hash & hash;
            }}
            var index = Math.abs(hash + depth * 3) % colorPalette_{widget_id.replace("-", "")}.length;
            return colorPalette_{widget_id.replace("-", "")}[index];
        }}

        chrononFlamegraphs['{widget_id}'] = {{
            data: {flamegraph_json},
            chart: null,
            initialized: false,
            isInverted: false,
            invertedData: null
        }};

        function initFlamegraph_{widget_id.replace("-", "")}() {{
            var state = chrononFlamegraphs['{widget_id}'];
            if (!state || state.initialized) return;

            var container = document.getElementById('{flamegraph_container_id}');
            if (!container) return;

            try {{
                var width = Math.max(container.clientWidth || 800, 400);

                state.chart = flamegraph()
                    .width(width)
                    .cellHeight(20)
                    .transitionDuration(300)
                    .minFrameSize(3)
                    .sort(true)
                    .selfValue(false)
                    .setColorMapper(colorMapper_{widget_id.replace("-", "")})
                    .title("");

                d3.select(container)
                    .datum(state.data)
                    .call(state.chart);

                state.initialized = true;
            }} catch (e) {{
                console.error('Flamegraph init error:', e);
                container.innerHTML = '<div style="padding:20px;color:#666;">Error rendering flamegraph</div>';
            }}
        }}

        // Initialize when tab becomes visible
        window.chrononInitFlamegraph = function(widgetId) {{
            if (widgetId === '{widget_id}') {{
                requestAnimationFrame(function() {{
                    initFlamegraph_{widget_id.replace("-", "")}();
                }});
            }}
        }};

        // Generate inverted flamegraph data
        function generateInvertedData(data) {{
            var invertedRoot = {{
                name: data.name,
                value: data.value,
                children: {{}}
            }};

            function getNodeKey(node) {{
                return node.name || 'unknown';
            }}

            function accumulateNode(parent, frame, leafValue) {{
                var key = getNodeKey(frame);
                if (!parent.children[key]) {{
                    parent.children[key] = {{
                        name: frame.name,
                        value: 0,
                        children: {{}}
                    }};
                }}
                parent.children[key].value += leafValue;
                return parent.children[key];
            }}

            function processLeaf(path, leafValue) {{
                if (!path || path.length === 0) return;
                var parent = invertedRoot;
                // Start from the leaf and go up
                for (var i = path.length - 1; i >= 0; i--) {{
                    parent = accumulateNode(parent, path[i], leafValue);
                }}
            }}

            function traverse(path, node) {{
                var children = node.children || [];
                var childValue = children.reduce(function(sum, c) {{ return sum + c.value; }}, 0);
                var selfValue = node.value - childValue;

                if (selfValue > 0) {{
                    processLeaf(path.concat([node]), selfValue);
                }}

                children.forEach(function(child) {{
                    traverse(path.concat([node]), child);
                }});
            }}

            function convertToArray(node) {{
                if (node.children && typeof node.children === 'object' && !Array.isArray(node.children)) {{
                    node.children = Object.values(node.children);
                    node.children.sort(function(a, b) {{ return b.value - a.value; }});
                    node.children.forEach(convertToArray);
                }}
                return node;
            }}

            var children = data.children || [];
            if (children.length === 0) {{
                processLeaf([data], data.value);
            }} else {{
                children.forEach(function(child) {{
                    traverse([], child);
                }});
            }}

            return convertToArray(invertedRoot);
        }}

        // Flamegraph API
        window.chrononResetFlamegraph = function(widgetId) {{
            var state = chrononFlamegraphs[widgetId];
            if (state && state.chart) {{
                state.chart.resetZoom();
            }}
        }};

        window.chrononSearchFlamegraph = function(widgetId, term) {{
            var state = chrononFlamegraphs[widgetId];
            if (!state || !state.chart) return;

            var container = document.getElementById(widgetId + '-flamegraph');
            if (!container) return;

            // Clear previous search highlighting
            d3.select(container).selectAll('rect')
                .classed('search-match', false)
                .classed('search-dim', false);

            if (!term || term.trim().length === 0) {{
                return;
            }}

            var searchTerm = term.trim().toLowerCase();
            var matchCount = 0;

            d3.select(container).selectAll('rect').each(function(d) {{
                if (d && d.data) {{
                    var name = (d.data.name || '').toLowerCase();
                    var matches = name.includes(searchTerm);

                    if (matches) {{
                        matchCount++;
                        d3.select(this).classed('search-match', true);
                    }} else {{
                        d3.select(this).classed('search-dim', true);
                    }}
                }}
            }});

            // Update search input styling
            var searchInput = container.parentElement.querySelector('.flamegraph-search');
            if (searchInput) {{
                searchInput.classList.remove('has-matches', 'no-matches');
                searchInput.classList.add(matchCount > 0 ? 'has-matches' : 'no-matches');
            }}
        }};

        window.chrononToggleInvert = function(widgetId) {{
            if (widgetId !== '{widget_id}') return;

            var state = chrononFlamegraphs[widgetId];
            if (!state) return;

            state.isInverted = !state.isInverted;

            // Update button state
            var btn = document.getElementById(widgetId + '-invert-btn');
            if (btn) {{
                btn.classList.toggle('active', state.isInverted);
            }}

            // Generate inverted data on first use
            if (state.isInverted && !state.invertedData) {{
                state.invertedData = generateInvertedData(state.data);
            }}

            // Re-render with appropriate data
            var container = document.getElementById(widgetId + '-flamegraph');
            if (!container) return;

            container.innerHTML = '';
            state.initialized = false;

            var dataToRender = state.isInverted ? state.invertedData : state.data;
            var width = Math.max(container.clientWidth || 800, 400);

            state.chart = flamegraph()
                .width(width)
                .cellHeight(20)
                .transitionDuration(300)
                .minFrameSize(3)
                .sort(true)
                .selfValue(false)
                .inverted(state.isInverted)
                .setColorMapper(colorMapper_{widget_id.replace("-", "")})
                .title("");

            d3.select(container)
                .datum(dataToRender)
                .call(state.chart);
        }};
    }})();
    </script>
    """)

    return "\n".join(html_parts)


def render_text_heatmap(
    source_code: str,
    profile: "Profile",
    source_file: str,
    use_self: bool = False,
) -> str:
    """
    Render source code as colored terminal text.

    For use outside of Jupyter notebooks.

    Args:
        source_code: The original source code string.
        profile: Profile object from read_profile().
        source_file: Path to the source file.
        use_self: If True, use self time instead of cumulative time.

    Returns:
        ANSI-colored text string.
    """
    heatmap_data = profile._heatmap_data(source_file)
    if use_self:
        file_times = heatmap_data.self_line_times
        mode_label = "Self"
    else:
        file_times = heatmap_data.cumulative_line_times
        mode_label = "Cumulative"

    total_time = sum(file_times.values()) if file_times else 0
    lines = source_code.split("\n")

    # ANSI color codes
    RESET = "\033[0m"
    BOLD = "\033[1m"
    DIM = "\033[2m"
    RED_BG = "\033[41m"
    YELLOW_BG = "\033[43m"

    result = []
    result.append(
        f"{DIM}Mode: {mode_label} | Samples: {profile.sample_count} | Total: {_format_time(total_time)}{RESET}"
    )
    result.append("")

    for lineno, line_content in enumerate(lines, start=1):
        time_us = file_times.get(lineno, 0)
        percentage = (time_us / total_time * 100) if total_time > 0 else 0

        # Format line number
        line_num_str = f"{lineno:4d}"

        # Format percentage
        if percentage >= 0.1:
            pct_str = f"{percentage:5.1f}%"
        else:
            pct_str = "      "

        # Format time
        if time_us > 0:
            time_str = f"{_format_time(time_us):>8s}"
        else:
            time_str = "        "

        # Apply coloring based on percentage
        if percentage > 30:
            prefix = f"{RED_BG}{BOLD}"
        elif percentage > 10:
            prefix = f"{YELLOW_BG}{BOLD}"
        elif percentage > 5:
            prefix = BOLD
        else:
            prefix = ""

        suffix = RESET if prefix else ""

        result.append(
            f"{DIM}{line_num_str}{RESET} {pct_str} {time_str}  {prefix}{line_content}{suffix}"
        )

    return "\n".join(result)
