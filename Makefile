# chronon - a sampling profiler for Python processes
#
# This Makefile wraps common cargo workflows so you can type
# `make test` instead of remembering the flags.  Cargo is still
# the source of truth; nothing here does anything cargo can't.

CARGO       ?= cargo
CLIPPY_ARGS ?= --all-targets --all-features -- -D warnings

# Detect platform once
UNAME_S := $(shell uname -s)

# ---------------------------------------------------------------
#  Build
# ---------------------------------------------------------------

.PHONY: build build-release install

build:                          ## Debug build (all features)
	$(CARGO) build --all-features

build-release:                  ## Optimised release build
	$(CARGO) build --release --all-features
ifeq ($(UNAME_S),Darwin)
	@echo "\n-> Codesigning for macOS debugger entitlement"
	scripts/codesign_macos_debugger.sh
endif

install: build-release          ## Install chronon to ~/.cargo/bin
	$(CARGO) install --path . --all-features

# ---------------------------------------------------------------
#  Quality
# ---------------------------------------------------------------

.PHONY: check fmt lint test test-unit bench

check:                          ## Type-check without codegen
	$(CARGO) check --all-targets --all-features

fmt:                            ## Format all code (rustfmt)
	$(CARGO) fmt --all

lint:                           ## Clippy with warnings as errors
	$(CARGO) clippy $(CLIPPY_ARGS)

test:                           ## Run all tests (sudo on macOS for task_for_pid)
ifeq ($(UNAME_S),Darwin)
	sudo -E $(CARGO) test --all-features
else
	$(CARGO) test --all-features
endif

test-unit:                      ## Unit tests only (no integration tests, no sudo)
	$(CARGO) test --all-features --lib

bench:                          ## Run benchmarks (set CHRONON_BENCH_PYTHON)
	$(CARGO) bench

# ---------------------------------------------------------------
#  Coverage
# ---------------------------------------------------------------

.PHONY: coverage coverage-html

coverage:                       ## Generate lcov coverage report
	$(CARGO) llvm-cov --all-features --lcov --output-path lcov.info
	@echo "-> lcov.info written"

coverage-html:                  ## Open HTML coverage report in browser
	$(CARGO) llvm-cov --all-features --html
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

ci: lint test                   ## What CI runs (lint + test)

all: fmt lint test              ## Format, lint, and full test suite

# ---------------------------------------------------------------
#  Help
# ---------------------------------------------------------------

.PHONY: help
help:                           ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*##' $(MAKEFILE_LIST) | \
	  awk -F ':.*## ' '{ printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2 }'

.DEFAULT_GOAL := help
