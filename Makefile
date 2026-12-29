# Plugged-In Desktop (Rune) — macOS & Linux client.

.PHONY: run build check pins scripts-test fmt codesign ast-grep clippy test hooks qa-remote install install-release install-dev open clean

UNAME_S := $(shell uname -s)
CARGO ?= cargo
DIST_CARGO_ENV := env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR
# Auto-wire Ohm's shared build directory and bundled wild linker on Linux x86_64 ONLY for
# pure local development goals. Stock Rust, empty goals, build/install/install-release/codesign/
# qa-remote/hooks/open/clean, and mixed invocations are left untouched.
OHM_DEV_GOALS := run check pins scripts-test fmt ast-grep clippy test install-dev
ifeq ($(RUSTUP_TOOLCHAIN),ohm)
ifneq ($(strip $(MAKECMDGOALS)),)
ifeq ($(filter-out $(OHM_DEV_GOALS),$(MAKECMDGOALS)),)
export CARGO_BUILD_BUILD_DIR ?= $(HOME)/.cache/ohm-build-dir
ifeq ($(shell uname -s)-$(shell uname -m),Linux-x86_64)
export RUSTFLAGS :=
endif
endif
endif
endif
ifeq ($(UNAME_S),Linux)
# Only add /usr/lib/x86_64-linux-gnu for local dev/run/build/test goals so install,
# install-release, and install-dev run scripts/install-linux.sh with the caller's unmodified LD_LIBRARY_PATH.
ifeq ($(filter install install-release install-dev,$(MAKECMDGOALS)),)
ifneq ($(wildcard /usr/lib/x86_64-linux-gnu),)
export LD_LIBRARY_PATH := $(if $(LD_LIBRARY_PATH),$(if $(filter /usr/lib/x86_64-linux-gnu,$(subst :, ,$(LD_LIBRARY_PATH))),$(LD_LIBRARY_PATH),$(LD_LIBRARY_PATH):/usr/lib/x86_64-linux-gnu),/usr/lib/x86_64-linux-gnu)
endif
endif
export RUST_MIN_STACK ?= 8388608
endif
QA_INSTANCE ?= boat
QA_OUT ?=
SOMEWHERE_DIR ?= ../somewhere
INSTALL_DIR ?= /Applications

run:
	$(CARGO) run

build:
	$(DIST_CARGO_ENV) $(CARGO) build --release

# One plugged-in rev, one Rune rev, no obsolete Rune patches, and profile/observer guards.
pins:
	python3 scripts/check-pins.py --self-test
	python3 scripts/check-pins.py

scripts-test:
	python3 scripts/test_check_codesign.py
	python3 scripts/test_release_catalog.py
	python3 scripts/test_rune_smoke.py
	python3 scripts/test_score_camera.py
	uv run --no-project --python 3.14 --with numpy --with scipy --with matplotlib --with loguru scripts/test_camera_av_eval.py
	uv run --no-project --python 3.14 --with numpy --with matplotlib --with loguru --with pytest scripts/test_kvm_motion_eval.py

fmt:
	$(CARGO) fmt --all -- --check

clippy:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

test:
	$(CARGO) test --workspace

codesign:
	python3 scripts/check-codesign.py

ast-grep:
	bash scripts/ast-grep.sh

check: pins scripts-test fmt codesign ast-grep clippy test

hooks:
	@current="$$(git config --get core.hooksPath || true)"; \
	if [ -n "$$current" ] && [ "$$current" != ".githooks" ] && [ "$${FORCE:-0}" != "1" ]; then \
		echo "error: core.hooksPath is already set to '$$current' (re-run with FORCE=1 to override)" >&2; \
		exit 1; \
	fi; \
	git config core.hooksPath .githooks

qa-remote:
	@if [ ! -f "$(SOMEWHERE_DIR)/tools/scripts/boat-desktop-qa.py" ]; then \
		echo "error: $(SOMEWHERE_DIR)/tools/scripts/boat-desktop-qa.py not found (set SOMEWHERE_DIR=/path/to/somewhere)" >&2; \
		exit 1; \
	fi
	uv run --no-project --python 3.14 "$(SOMEWHERE_DIR)/tools/scripts/boat-desktop-qa.py" smoke \
		--app plugged-in-desktop --instance "$(QA_INSTANCE)" --local-src .$(if $(strip $(QA_OUT)), --out "$(QA_OUT)")

install:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh --profile fast-release --no-deps
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile fast-release --dir "$(INSTALL_DIR)"
endif

install-release:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh --profile release --no-deps
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile release --dir "$(INSTALL_DIR)"
endif

install-dev:
ifeq ($(UNAME_S),Linux)
	bash scripts/install-linux.sh --profile dev --no-deps
else
	bash scripts/install-macos.sh --profile dev --dir "$(INSTALL_DIR)"
endif

open:
	open -a "$(INSTALL_DIR)/Plugged-In.app"

clean:
	$(CARGO) clean
