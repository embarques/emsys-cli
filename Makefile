.PHONY: build install-cli check

# All CLI implementation and installation belong to this Rust repository.
build:
	cargo build --release --locked

install-cli:
	./scripts/install.sh $(INSTALL_ARGS)

check:
	cargo fmt --check
	cargo clippy --all-targets --all-features -- -D warnings
	cargo test
