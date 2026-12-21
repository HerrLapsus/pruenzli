.PHONY: fmt fmt-check lint test check build review-dry-run tui gui dev-up dev-shell dev-down

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

lint:
	cargo clippy --workspace --all-targets -- -D warnings

test:
	cargo test --workspace

check: fmt-check lint test

build:
	cargo build --workspace

review-dry-run:
	cargo run -p pruenzli-cli -- review --repo . --base main --dry-run

tui:
	cargo run -p pruenzli-tui -- --repo .

gui:
	cargo run -p pruenzli-gui -- --repo .

dev-up:
	docker compose up -d --build dev

dev-shell:
	docker compose exec dev bash

dev-down:
	docker compose down
