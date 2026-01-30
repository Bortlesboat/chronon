/**
 * Chronon Profile Heatmap JavaScript
 * Handles interactive functionality for the profile visualization.
 */

(function() {
    'use strict';

    // These will be injected by the Python code per-widget
    let OPCODE_NAMES = {};
    let OPCODE_DEOPT = {};

    function getOpcodeName(opcode) {
        return OPCODE_NAMES[opcode] || 'OP_' + opcode;
    }

    function getBaseOpcode(opcode) {
        return OPCODE_DEOPT[opcode];
    }

    function isSpecialized(opcode) {
        return OPCODE_DEOPT.hasOwnProperty(opcode);
    }

    function escapeHtml(text) {
        const div = document.createElement('div');
        div.textContent = text;
        return div.innerHTML;
    }

    function renderBytecodePanel(panel, opcodes, lineWrapper) {
        if (!opcodes || Object.keys(opcodes).length === 0) {
            panel.innerHTML = '<div class="bytecode-empty">No bytecode data</div>';
            return;
        }

        // Format: {opcode: {count: N, positions: {"col,end_col": count}}}
        const sorted = Object.entries(opcodes)
            .map(([op, data]) => {
                const count = typeof data === 'object' ? data.count : data;
                const positions = typeof data === 'object' ? data.positions : {};
                return [parseInt(op), count, positions];
            })
            .sort((a, b) => b[1] - a[1]);

        const totalSamples = sorted.reduce((sum, [_, count]) => sum + count, 0);
        const maxSamples = sorted[0][1];

        // Calculate specialization stats
        let specializedSamples = 0;
        let specializedCount = 0;
        sorted.forEach(([op, count]) => {
            if (isSpecialized(op)) {
                specializedSamples += count;
                specializedCount++;
            }
        });
        const specPct = totalSamples > 0 ? Math.round(100 * specializedSamples / totalSamples) : 0;

        let html = '';

        // Specialization summary
        if (specializedCount > 0) {
            const specClass = specPct >= 80 ? 'high' : specPct >= 40 ? 'medium' : 'low';
            html += '<div class="bytecode-spec-summary ' + specClass + '">' +
                '<span class="spec-pct">' + specPct + '%</span>' +
                '<span class="spec-label">Specialized</span>' +
                '<span class="spec-detail">' + specializedCount + ' of ' + sorted.length + ' opcodes</span>' +
                '</div>';
        }

        // Header row
        html += '<div class="bytecode-header">' +
            '<span>Opcode</span>' +
            '<span style="text-align: right;">Samples</span>' +
            '<span>Heat</span>' +
            '</div>';

        // Instruction rows with position data
        sorted.forEach(([op, count, positions]) => {
            const name = getOpcodeName(op);
            const specialized = isSpecialized(op);
            const baseOp = specialized ? getBaseOpcode(op) : null;
            const baseName = baseOp !== null ? getOpcodeName(baseOp) : null;

            const pct = totalSamples > 0 ? Math.round(100 * count / totalSamples) : 0;
            const barWidth = maxSamples > 0 ? Math.round(60 * count / maxSamples) : 0;
            const hotClass = pct > 30 ? 'hot' : '';

            const opnameClass = specialized ? 'bytecode-opname specialized' : 'bytecode-opname';
            const baseOpHtml = baseName ? '<span class="base-op">(' + baseName + ')</span>' : '';

            const posData = JSON.stringify(positions);

            html += '<div class="bytecode-instruction" data-op="' + op + '" data-positions=\'' + posData.replace(/'/g, "&#39;") + '\' data-specialized="' + specialized + '" data-hot="' + (pct > 30) + '">' +
                '<span class="' + opnameClass + '">' + name + baseOpHtml + '</span>' +
                '<span class="bytecode-samples ' + hotClass + '">' + count + '</span>' +
                '<div class="bytecode-heatbar"><div class="bytecode-heatbar-fill" style="width: ' + barWidth + 'px;"></div></div>' +
                '</div>';
        });

        panel.innerHTML = html;

        // Add hover handlers for inline highlighting
        panel.querySelectorAll('.bytecode-instruction').forEach(instr => {
            instr.addEventListener('mouseenter', function() {
                highlightCodeSpan(lineWrapper, this);
            });
            instr.addEventListener('mouseleave', function() {
                clearCodeHighlight(lineWrapper);
            });
        });
    }

    function highlightCodeSpan(lineWrapper, instrEl) {
        const codeEl = lineWrapper.querySelector('.code');
        if (!codeEl) return;

        const positions = JSON.parse(instrEl.dataset.positions || '{}');
        const specialized = instrEl.dataset.specialized === 'true';
        const hot = instrEl.dataset.hot === 'true';

        let originalText = codeEl.dataset.originalText;
        if (!originalText) {
            originalText = codeEl.textContent;
            codeEl.dataset.originalText = originalText;
        }

        const highlights = [];
        for (const [posKey, count] of Object.entries(positions)) {
            const [col, endCol] = posKey.split(',').map(Number);
            if (!isNaN(col) && !isNaN(endCol) && col >= 0 && endCol > col) {
                highlights.push({col, endCol, count});
            }
        }

        if (highlights.length === 0) {
            instrEl.classList.add('highlight');
            return;
        }

        highlights.sort((a, b) => b.col - a.col);

        let html = escapeHtml(originalText);
        let chars = [...originalText];

        highlights.forEach(h => {
            if (h.col < chars.length && h.endCol <= chars.length) {
                const before = escapeHtml(chars.slice(0, h.col).join(''));
                const highlighted = escapeHtml(chars.slice(h.col, h.endCol).join(''));
                const after = escapeHtml(chars.slice(h.endCol).join(''));

                const highlightClass = 'code-highlight' + (specialized ? ' specialized' : '') + (hot ? ' hot' : '');
                html = before + '<span class="' + highlightClass + '">' + highlighted + '</span>' + after;
                chars = [...originalText];
            }
        });

        codeEl.innerHTML = html;
        instrEl.classList.add('highlight');
    }

    function clearCodeHighlight(lineWrapper) {
        const codeEl = lineWrapper.querySelector('.code');
        if (codeEl && codeEl.dataset.originalText) {
            codeEl.textContent = codeEl.dataset.originalText;
        }

        lineWrapper.querySelectorAll('.bytecode-instruction.highlight').forEach(el => {
            el.classList.remove('highlight');
        });
    }

    function getSpecColor(specPct) {
        if (specPct >= 80) {
            return 'rgba(46, 125, 50, 0.25)';
        } else if (specPct >= 40) {
            return 'rgba(139, 195, 74, 0.2)';
        } else if (specPct > 0) {
            return 'rgba(158, 158, 158, 0.15)';
        }
        return '#f8f8f8';
    }

    function calcSpecPct(opcodesData) {
        if (!opcodesData) return 0;
        try {
            const opcodes = JSON.parse(opcodesData);
            let total = 0;
            let specialized = 0;
            for (const [op, data] of Object.entries(opcodes)) {
                const count = typeof data === 'object' ? data.count : data;
                total += count;
                if (isSpecialized(op)) {
                    specialized += count;
                }
            }
            return total > 0 ? Math.round(100 * specialized / total) : 0;
        } catch (e) {
            return 0;
        }
    }

    // Public API
    window.chrononInit = function(widgetId, opcodeNames, opcodeDeopt) {
        OPCODE_NAMES = opcodeNames;
        OPCODE_DEOPT = opcodeDeopt;
    };

    window.chrononToggleBytecode = function(btn) {
        const wrapper = btn.closest('.line-wrapper');
        const panel = wrapper.querySelector('.bytecode-panel');
        const line = wrapper.querySelector('.line');

        const isExpanded = panel.classList.contains('expanded');

        if (isExpanded) {
            panel.classList.remove('expanded');
            btn.classList.remove('expanded');
            clearCodeHighlight(wrapper);
        } else {
            if (!panel.dataset.rendered) {
                const opcodesData = line.dataset.opcodes;
                if (opcodesData) {
                    try {
                        const opcodes = JSON.parse(opcodesData);
                        renderBytecodePanel(panel, opcodes, wrapper);
                        panel.dataset.rendered = 'true';
                    } catch (e) {
                        panel.innerHTML = '<div class="bytecode-empty">Error loading bytecode</div>';
                    }
                }
            }
            panel.classList.add('expanded');
            btn.classList.add('expanded');
        }
    };

    window.chrononToggleAllBytecode = function(widgetId) {
        const widget = document.getElementById(widgetId);
        if (!widget) return;

        const allBtn = widget.querySelector('.bytecode-expand-all');
        const toggleBtns = widget.querySelectorAll('.bytecode-toggle');
        const panels = widget.querySelectorAll('.bytecode-panel');

        const isExpanded = allBtn.classList.contains('expanded');

        if (isExpanded) {
            allBtn.classList.remove('expanded');
            panels.forEach(panel => panel.classList.remove('expanded'));
            toggleBtns.forEach(btn => btn.classList.remove('expanded'));
            widget.querySelectorAll('.line-wrapper').forEach(wrapper => {
                clearCodeHighlight(wrapper);
            });
        } else {
            allBtn.classList.add('expanded');
            toggleBtns.forEach(btn => {
                const wrapper = btn.closest('.line-wrapper');
                const panel = wrapper.querySelector('.bytecode-panel');
                const line = wrapper.querySelector('.line');

                if (!panel.dataset.rendered) {
                    const opcodesData = line.dataset.opcodes;
                    if (opcodesData) {
                        try {
                            const opcodes = JSON.parse(opcodesData);
                            renderBytecodePanel(panel, opcodes, wrapper);
                            panel.dataset.rendered = 'true';
                        } catch (e) {}
                    }
                }

                panel.classList.add('expanded');
                btn.classList.add('expanded');
            });
        }
    };

    window.chrononSwitchTab = function(widgetId, tabName) {
        const widget = document.getElementById(widgetId);
        if (!widget) return;

        // Update tab buttons
        widget.querySelectorAll('.tab-btn').forEach(btn => {
            btn.classList.toggle('active', btn.dataset.tab === tabName);
        });

        // Update tab content
        widget.querySelectorAll('.tab-content').forEach(content => {
            content.classList.toggle('active', content.dataset.tab === tabName);
        });

        // Initialize flamegraph when switching to that tab
        if (tabName === 'flamegraph' && window.chrononInitFlamegraph) {
            window.chrononInitFlamegraph(widgetId);
        }
    };

    window.chrononToggle = function(widgetId, mode) {
        const widget = document.getElementById(widgetId);
        if (!widget) return;

        widget.querySelectorAll('.toggle-btn').forEach(btn => {
            btn.classList.toggle('active', btn.dataset.mode === mode);
        });

        widget.querySelectorAll('.line').forEach(line => {
            if (mode === 'spec') {
                const opcodesData = line.dataset.opcodes;
                const specPct = calcSpecPct(opcodesData);
                const specColor = getSpecColor(specPct);

                line.style.backgroundColor = specColor;

                const pctSpan = line.querySelector('.pct');
                if (pctSpan) {
                    if (specPct > 0) {
                        pctSpan.textContent = specPct + '%';
                        pctSpan.className = 'pct ' + (specPct >= 80 ? 'pct-spec-high' : specPct >= 40 ? 'pct-spec-medium' : 'pct-spec-low');
                    } else {
                        pctSpan.textContent = '';
                        pctSpan.className = 'pct pct-low';
                    }
                }

                const timeSpan = line.querySelector('.time');
                if (timeSpan) {
                    timeSpan.textContent = '';
                }

                // Hide the bar completely in spec mode - don't show green bars
                const barFill = line.querySelector('.bar-fill');
                if (barFill) {
                    barFill.style.width = '0px';
                    barFill.style.background = 'transparent';
                }

                const codeSpan = line.querySelector('.code');
                if (codeSpan && line.dataset.specCode) {
                    codeSpan.innerHTML = line.dataset.specCode;
                }
            } else {
                const prefix = mode === 'self' ? 'self' : 'cum';

                line.style.backgroundColor = line.dataset[prefix + 'Bg'];

                const pctSpan = line.querySelector('.pct');
                if (pctSpan) {
                    pctSpan.textContent = line.dataset[prefix + 'Pct'];
                    pctSpan.className = 'pct ' + line.dataset[prefix + 'PctClass'];
                }

                const timeSpan = line.querySelector('.time');
                if (timeSpan) {
                    timeSpan.textContent = line.dataset[prefix + 'Time'];
                }

                const barFill = line.querySelector('.bar-fill');
                if (barFill) {
                    barFill.style.width = line.dataset[prefix + 'BarWidth'] + 'px';
                    barFill.style.background = line.dataset[prefix + 'BarColor'];
                }

                const codeSpan = line.querySelector('.code');
                if (codeSpan && line.dataset.plainCode) {
                    codeSpan.innerHTML = line.dataset.plainCode;
                }
            }
        });
    };
})();
