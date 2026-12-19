# Plugged-In Desktop (Rune) — macOS & Linux client.

.PHONY: run build check pins fmt codesign clippy test qa-remote install install-dev open clean

CARGO ?= cargo
QA_INSTANCE ?= boat
QA_OUT ?= /tmp/plugged-in-desktop-qa
INSTALL_DIR ?= /Applications

run:
	$(CARGO) run

build:
	$(CARGO) build --release

# One plugged-in rev, one Rune rev, and exactly Rune's five required [patch.crates-io] entries.
pins:
	python3 scripts/check-pins.py

fmt:
	$(CARGO) fmt --all -- --check

clippy:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

test:
	$(CARGO) test --workspace

codesign:
	python3 scripts/check-codesign.py

check: pins fmt codesign clippy test

qa-remote:
	uv run --no-project --python 3.14 ../somewhere/tools/scripts/boat-desktop-qa.py smoke \
		--app plugged-in-desktop --instance "$(QA_INSTANCE)" --local-src . --out "$(QA_OUT)"

install:
	bash scripts/install-macos.sh --profile release --dir "$(INSTALL_DIR)"

install-dev:
	bash scripts/install-macos.sh --profile dev --dir "$(INSTALL_DIR)"

open:
	open -a "$(INSTALL_DIR)/Plugged-In.app"

clean:
	$(CARGO) clean
