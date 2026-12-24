.PHONY: build build-cli install-cli check

PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
SUDO ?= sudo

# Build as the current user; elevate only the final installation if needed.
build: build-cli

build-cli:
	cargo build --release --locked

install-cli:
	SUDO="$(SUDO)" ./scripts/install.sh --bin-dir "$(BINDIR)" $(INSTALL_ARGS)

check:
	cargo fmt --check
	cargo clippy --all-targets --all-features -- -D warnings
	cargo test
