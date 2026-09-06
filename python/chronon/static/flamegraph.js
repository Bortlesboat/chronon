function chrononSetupFlamegraph(targetWidgetId, flamegraphData) {
    var chrononFlamegraphs = window.chrononFlamegraphs || {};
    window.chrononFlamegraphs = chrononFlamegraphs;
    var colorPalette = [
        '#4a90d9', '#5b9bd5', '#6ba6d1', '#7bb1cd', '#8bbcc9',
        '#9cc7c5', '#acd2c1', '#bcddbd', '#cce8b9', '#dcf3b5',
        '#ffe066', '#ffcc66', '#ffb366', '#ff9966', '#ff8066',
        '#ff6666', '#ff5c5c', '#ff5252', '#ef5350', '#e53935'
    ];

    function colorMapper(d, originalColor) {
        var depth = d.depth || 0;
        var hash = 0;
        var name = d.data ? d.data.name : (d.name || '');
        for (var i = 0; i < name.length; i++) {
            hash = ((hash << 5) - hash) + name.charCodeAt(i);
            hash = hash & hash;
        }
        var index = Math.abs(hash + depth * 3) % colorPalette.length;
        return colorPalette[index];
    }

    chrononFlamegraphs[targetWidgetId] = {
        data: flamegraphData,
        chart: null,
        initialized: false,
        isInverted: false,
        invertedData: null
    };

    function initFlamegraph() {
        var state = chrononFlamegraphs[targetWidgetId];
        if (!state || state.initialized) return;

        var container = document.getElementById(targetWidgetId + '-flamegraph');
        if (!container) return;

        try {
            var width = Math.max(container.clientWidth || 800, 400);

            state.chart = flamegraph()
                .width(width)
                .cellHeight(20)
                .transitionDuration(300)
                .minFrameSize(3)
                .sort(true)
                .selfValue(false)
                .setColorMapper(colorMapper)
                .title("");

            d3.select(container)
                .datum(state.data)
                .call(state.chart);

            state.initialized = true;
        } catch (e) {
            console.error('Flamegraph init error:', e);
            container.innerHTML = '<div style="padding:20px;color:#666;">Error rendering flamegraph</div>';
        }
    }
    window.chrononInitFlamegraph = function(widgetId) {
        if (widgetId === targetWidgetId) {
            requestAnimationFrame(function() {
                initFlamegraph();
            });
        }
    };
    function generateInvertedData(data) {
        var invertedRoot = {
            name: data.name,
            value: data.value,
            children: {}
        };

        function getNodeKey(node) {
            return node.name || 'unknown';
        }

        function accumulateNode(parent, frame, leafValue) {
            var key = getNodeKey(frame);
            if (!parent.children[key]) {
                parent.children[key] = {
                    name: frame.name,
                    value: 0,
                    children: {}
                };
            }
            parent.children[key].value += leafValue;
            return parent.children[key];
        }

        function processLeaf(path, leafValue) {
            if (!path || path.length === 0) return;
            var parent = invertedRoot;
            for (var i = path.length - 1; i >= 0; i--) {
                parent = accumulateNode(parent, path[i], leafValue);
            }
        }

        function traverse(path, node) {
            var children = node.children || [];
            var childValue = children.reduce(function(sum, c) { return sum + c.value; }, 0);
            var selfValue = node.value - childValue;

            if (selfValue > 0) {
                processLeaf(path.concat([node]), selfValue);
            }

            children.forEach(function(child) {
                traverse(path.concat([node]), child);
            });
        }

        function convertToArray(node) {
            if (node.children && typeof node.children === 'object' && !Array.isArray(node.children)) {
                node.children = Object.values(node.children);
                node.children.sort(function(a, b) { return b.value - a.value; });
                node.children.forEach(convertToArray);
            }
            return node;
        }

        var children = data.children || [];
        if (children.length === 0) {
            processLeaf([data], data.value);
        } else {
            children.forEach(function(child) {
                traverse([], child);
            });
        }

        return convertToArray(invertedRoot);
    }
    window.chrononResetFlamegraph = function(widgetId) {
        var state = chrononFlamegraphs[widgetId];
        if (state && state.chart) {
            state.chart.resetZoom();
        }
    };

    window.chrononSearchFlamegraph = function(widgetId, term) {
        var state = chrononFlamegraphs[widgetId];
        if (!state || !state.chart) return;

        var container = document.getElementById(widgetId + '-flamegraph');
        if (!container) return;
        d3.select(container).selectAll('rect')
            .classed('search-match', false)
            .classed('search-dim', false);

        if (!term || term.trim().length === 0) {
            return;
        }

        var searchTerm = term.trim().toLowerCase();
        var matchCount = 0;

        d3.select(container).selectAll('rect').each(function(d) {
            if (d && d.data) {
                var name = (d.data.name || '').toLowerCase();
                var matches = name.includes(searchTerm);

                if (matches) {
                    matchCount++;
                    d3.select(this).classed('search-match', true);
                } else {
                    d3.select(this).classed('search-dim', true);
                }
            }
        });
        var searchInput = container.parentElement.querySelector('.flamegraph-search');
        if (searchInput) {
            searchInput.classList.remove('has-matches', 'no-matches');
            searchInput.classList.add(matchCount > 0 ? 'has-matches' : 'no-matches');
        }
    };

    window.chrononToggleInvert = function(widgetId) {
        if (widgetId !== targetWidgetId) return;

        var state = chrononFlamegraphs[widgetId];
        if (!state) return;

        state.isInverted = !state.isInverted;
        var btn = document.getElementById(widgetId + '-invert-btn');
        if (btn) {
            btn.classList.toggle('active', state.isInverted);
        }
        if (state.isInverted && !state.invertedData) {
            state.invertedData = generateInvertedData(state.data);
        }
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
            .setColorMapper(colorMapper)
            .title("");

        d3.select(container)
            .datum(dataToRender)
            .call(state.chart);
    };
}
