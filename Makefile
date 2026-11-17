# chronon - a sampling profiler for Python processes
#
# This Makefile wraps common cargo workflows so you can type
# `make test` instead of remembering the flags.  Cargo is still
# the source of truth; nothing here does anything cargo can't.

CARGO               ?= cargo
CARGO_LLVM_COV      ?= $(CARGO) llvm-cov
RUSTUP              ?= rustup
UV                  ?= uv
UV_PYTHON           ?= python3
UV_VENV_DIR         ?= .venv
CLIPPY_ARGS         ?= --locked --workspace --all-targets -- -D warnings
STRICT_CLIPPY_ARGS  ?= --workspace --lib --bins -- -D warnings -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic -D clippy::unreachable
PYTHON_PATHS        ?= python scripts
PY_TYPECHECK_PATHS  ?= python
PYTEST_ARGS         ?= --import-mode=importlib python/tests -q
PY_COVERAGE_DIR     ?= target/llvm-cov
PY_COVERAGE_OUTPUT  ?= $(PY_COVERAGE_DIR)/python-tests.lcov
PY_COVERAGE_HTML_DIR ?= $(PY_COVERAGE_DIR)/python-tests-html
PY_COVERAGE_REPORT_ARGS ?= \
  -p chronon-py \
  -p chronon-profiler \
  -p chronon-formats \
  -p chronon-model \
  -p chronon-native-engine \
  -p chronon-python-engine \
  -p chronon-process \
  -p chronon-suspend \
  -p chronon-unwind
UV_VENV_ABS         := $(abspath $(UV_VENV_DIR))
UV_ENV              = VIRTUAL_ENV="$(UV_VENV_ABS)" PATH="$(UV_VENV_ABS)/bin:$$PATH"
UV_RUN              = $(UV_ENV) $(UV) run --active --no-sync

# Detect platform once
UNAME_S := $(shell uname -s)

# ---------------------------------------------------------------
#  Build
# ---------------------------------------------------------------

.PHONY: build build-release install

build:                          ## Debug build
	$(CARGO) build

build-release:                  ## Optimised release build
	$(CARGO) build --release
ifeq ($(UNAME_S),Darwin)
	@echo "\n-> Codesigning for macOS debugger entitlement"
	scripts/codesign_macos_debugger.sh
endif

install: build-release          ## Install chronon to ~/.cargo/bin
	$(CARGO) install --path .

# ---------------------------------------------------------------
#  Quality
# ---------------------------------------------------------------

.PHONY: check fmt fmt-check lint lint-strict doc licenses py py-env py-lint py-typecheck py-format py-fix py-check py-test py-coverage py-coverage-html py-coverage-open test test-nextest test-unit bench

check:                          ## Type-check without codegen
	$(CARGO) check --all-targets

fmt:                            ## Format all code (rustfmt)
	$(CARGO) fmt --all

fmt-check:                      ## Check formatting without rewriting files
	$(CARGO) fmt --all -- --check

lint:                           ## Clippy with warnings as errors
	$(CARGO) clippy $(CLIPPY_ARGS)

lint-strict:                    ## Extra clippy denying unwrap/expect/panic (not run in CI)
	$(CARGO) clippy $(STRICT_CLIPPY_ARGS)

doc:                            ## Build rustdoc with warnings as errors and run doctests
	RUSTDOCFLAGS="-D warnings" $(CARGO) doc --locked --workspace --no-deps
	$(CARGO) test --locked --workspace --doc

licenses:                       ## Generate target/licenses.json for license review
	$(CARGO) fetch --locked
	mkdir -p target
	$(CARGO) about generate --locked --offline --workspace --all-features --fail \
		--format json -o target/licenses.json
	@echo "Review target/licenses.json and update LICENSES/dependencies.txt. See RELEASE.md."

py: py-check                    ## Run default Python quality checks

py-env:                         ## Create/update the project .venv with uv
	@if [ ! -x "$(UV_VENV_DIR)/bin/python" ] || ! "$(UV_VENV_DIR)/bin/python" -c "import sys" >/dev/null 2>&1; then \
		echo "-> Recreating $(UV_VENV_DIR) with uv"; \
		rm -rf "$(UV_VENV_DIR)"; \
		$(UV) venv --python "$(UV_PYTHON)" "$(UV_VENV_DIR)"; \
	fi
	@$(UV_ENV) $(UV) sync --active --extra dev

py-lint: py-env
	@$(UV_RUN) ruff format --check $(PYTHON_PATHS)
	@$(UV_RUN) ruff check $(PYTHON_PATHS)

py-typecheck: py-env
	@$(UV_RUN) ty check $(PY_TYPECHECK_PATHS)

py-format: py-env
	@$(UV_RUN) ruff format $(PYTHON_PATHS)

py-fix: py-env
	@$(UV_RUN) ruff check --fix $(PYTHON_PATHS)
	@$(UV_RUN) ruff format $(PYTHON_PATHS)

py-check: py-lint py-typecheck

py-test: py-env                 ## Run Python tests with uv
	@$(UV_RUN) pytest $(PYTEST_ARGS)

py-coverage: py-env             ## Measure Rust/PyO3 coverage exercised by Python tests
	@$(CARGO_LLVM_COV) --version >/dev/null 2>&1 || { \
		echo "cargo-llvm-cov is required; install with:"; \
		echo "  rustup component add llvm-tools-preview"; \
		echo "  cargo install cargo-llvm-cov"; \
		exit 1; \
	}
	@toolchain="$$($(RUSTUP) show active-toolchain 2>/dev/null | awk '{print $$1}')"; \
		if [ -z "$$toolchain" ] || ! $(RUSTUP) component list --installed --toolchain "$$toolchain" | grep -Eq '^llvm-tools(-preview)?'; then \
			echo "llvm-tools-preview is required for Rust coverage; install with:"; \
			echo "  rustup component add llvm-tools-preview$${toolchain:+ --toolchain $$toolchain}"; \
			exit 1; \
		fi
	@set -eu; \
		mkdir -p "$(PY_COVERAGE_DIR)"; \
		echo "-> Exporting cargo-llvm-cov environment"; \
		eval "$$($(CARGO_LLVM_COV) show-env --sh)"; \
		if [ -n "$${CARGO_LLVM_COV_TARGET_DIR:-}" ]; then \
			export CARGO_TARGET_DIR="$$CARGO_LLVM_COV_TARGET_DIR"; \
		fi; \
		echo "-> Cleaning previous Rust coverage artifacts"; \
		$(CARGO_LLVM_COV) clean --workspace; \
		echo "-> Building instrumented extension with maturin"; \
		$(UV_RUN) maturin develop --uv -v; \
		echo "-> Running Python tests"; \
		$(UV_RUN) pytest $(PYTEST_ARGS); \
		echo "-> Coverage summary"; \
		$(CARGO_LLVM_COV) report $(PY_COVERAGE_REPORT_ARGS); \
		echo "-> Writing LCOV report to $(PY_COVERAGE_OUTPUT)"; \
		$(CARGO_LLVM_COV) report $(PY_COVERAGE_REPORT_ARGS) --lcov --output-path "$(PY_COVERAGE_OUTPUT)"; \
		awk '/^SF:.*\/chronon-py\/src\// { in_pyo3 = 1; next } /^end_of_record$$/ { in_pyo3 = 0 } in_pyo3 && /^LH:[1-9][0-9]*$$/ { covered = 1 } END { exit !covered }' "$(PY_COVERAGE_OUTPUT)" || { \
			echo "coverage report is missing executed chronon-py sources"; \
			exit 1; \
		}; \
		echo "-> Rust/PyO3 coverage saved to $(PY_COVERAGE_OUTPUT)"; \
		echo "-> Open interactive HTML with: make py-coverage-html"

py-coverage-html: py-env        ## Build and open an HTML Rust/PyO3 coverage report from Python tests
	@$(CARGO_LLVM_COV) --version >/dev/null 2>&1 || { \
		echo "cargo-llvm-cov is required; install with:"; \
		echo "  rustup component add llvm-tools-preview"; \
		echo "  cargo install cargo-llvm-cov"; \
		exit 1; \
	}
	@toolchain="$$($(RUSTUP) show active-toolchain 2>/dev/null | awk '{print $$1}')"; \
		if [ -z "$$toolchain" ] || ! $(RUSTUP) component list --installed --toolchain "$$toolchain" | grep -Eq '^llvm-tools(-preview)?'; then \
			echo "llvm-tools-preview is required for Rust coverage; install with:"; \
			echo "  rustup component add llvm-tools-preview$${toolchain:+ --toolchain $$toolchain}"; \
			exit 1; \
		fi
	@set -eu; \
		mkdir -p "$(PY_COVERAGE_DIR)"; \
		echo "-> Exporting cargo-llvm-cov environment"; \
		eval "$$($(CARGO_LLVM_COV) show-env --sh)"; \
		if [ -n "$${CARGO_LLVM_COV_TARGET_DIR:-}" ]; then \
			export CARGO_TARGET_DIR="$$CARGO_LLVM_COV_TARGET_DIR"; \
		fi; \
		echo "-> Cleaning previous Rust coverage artifacts"; \
		$(CARGO_LLVM_COV) clean --workspace; \
		echo "-> Building instrumented extension with maturin"; \
		$(UV_RUN) maturin develop --uv -v; \
		echo "-> Running Python tests"; \
		$(UV_RUN) pytest $(PYTEST_ARGS); \
		echo "-> Generating HTML report in $(PY_COVERAGE_HTML_DIR)"; \
		$(CARGO_LLVM_COV) report $(PY_COVERAGE_REPORT_ARGS) --html --output-dir "$(PY_COVERAGE_HTML_DIR)"; \
		echo "-> Opening $(PY_COVERAGE_HTML_DIR)/index.html"; \
		open "$(PY_COVERAGE_HTML_DIR)/index.html" 2>/dev/null || \
		xdg-open "$(PY_COVERAGE_HTML_DIR)/index.html" 2>/dev/null || \
		echo "  (open it manually)"

py-coverage-open: py-coverage-html

test:                           ## Run all tests (sudo on macOS for task_for_pid)
ifeq ($(UNAME_S),Darwin)
	sudo -E $(CARGO) test
else
	$(CARGO) test
endif

test-nextest:                   ## Run all tests the way CI does (needs cargo-nextest)
ifeq ($(UNAME_S),Darwin)
	sudo -E $(CARGO) nextest run --locked --workspace
else
	$(CARGO) nextest run --locked --workspace
endif

test-unit:                      ## Unit tests only (no integration tests, no sudo)
	$(CARGO) test --lib

bench:                          ## Run benchmarks (set CHRONON_BENCH_PYTHON)
	$(CARGO) bench

# ---------------------------------------------------------------
#  Coverage
# ---------------------------------------------------------------

.PHONY: coverage coverage-html

coverage:                       ## Generate lcov coverage report
	$(CARGO) llvm-cov --lcov --output-path lcov.info
	@echo "-> lcov.info written"

coverage-html:                  ## Open HTML coverage report in browser
	$(CARGO) llvm-cov --html
	@echo "-> Opening target/llvm-cov/html/index.html"
	@open target/llvm-cov/html/index.html 2>/dev/null || \
	 xdg-open target/llvm-cov/html/index.html 2>/dev/null || \
	 echo "  (open it manually)"

# ---------------------------------------------------------------
#  Housekeeping
# ---------------------------------------------------------------

.PHONY: clean

clean:                          ## Remove build artifacts
	$(CARGO) clean

# ---------------------------------------------------------------
#  Combo targets
# ---------------------------------------------------------------

.PHONY: ci all

# Mirrors the format, clippy, docs, Python quality, and test jobs in
# .github/workflows/test.yml. CI additionally runs clippy and tests on macOS
# and ARM64, tests an installed wheel rather than the dev build, runs a
# static-release test pass and the Numba JIT unwinding test, builds the docs
# site, and runs the coverage and CLI smoke jobs; those are not reproduced here.
ci: fmt-check lint doc py-check py-test test-nextest ## Local equivalent of the main CI checks

all: fmt py-fix lint py-check py-test test ## Format, lint, and full test suite

# ---------------------------------------------------------------
#  Help
# ---------------------------------------------------------------

.PHONY: help
help:                           ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*##' $(MAKEFILE_LIST) | \
	  awk -F ':.*## ' '{ printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2 }'

.DEFAULT_GOAL := help
