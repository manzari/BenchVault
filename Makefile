# BenchVault — Tauri 2 (Rust backend + Vite/React frontend)
# Run all targets from the repo root.

.DEFAULT_GOAL := help
.PHONY: help install dev build frontend frontend-build \
        check fmt clippy test bindings clean \
        install-host clean-install-host reinstall uninstall \
        publish publish-only publish-link \
        shots-image spike-webgl spike-tauri seed-bin shots \
        promo promo-up promo-shots

VERSION := $(shell sed -n 's/^version = "\(.*\)"/\1/p' src-tauri/Cargo.toml | head -1)
DEB_DIR := src-tauri/target/release/bundle/deb
DEB := $(abspath $(wildcard $(DEB_DIR)/*_$(VERSION)_*.deb))

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) \
		| awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-16s\033[0m %s\n", $$1, $$2}'

## --- App (Tauri orchestrates both halves) ---

install: ## Install JS dependencies
	npm install

dev: ## Run the full app (Vite + Rust, hot reload on both sides)
	npm run tauri dev

build: ## Production bundles (.deb / .rpm / .AppImage on Linux)
	npm run tauri build

## --- Install on this host (Ubuntu/Debian — uses the .deb bundle) ---

install-host: build ## Build the .deb and install/upgrade it on this host
	$(eval DEB := $(abspath $(wildcard $(DEB_DIR)/*_$(VERSION)_*.deb)))
	@test -n "$(DEB)" || { echo "No .deb for version $(VERSION) under $(DEB_DIR)/ — run 'make build'"; exit 1; }
	@test $(words $(DEB)) -eq 1 || { echo "Multiple .deb files match version $(VERSION): $(DEB)"; exit 1; }
	@echo "Installing $(DEB)"
	sudo apt install -o APT::Sandbox::User=root -y --reinstall "$(DEB)"

clean-install-host: ## Full clean rebuild from scratch, then reinstall on this host
	$(MAKE) clean
	$(MAKE) build
	-sudo apt remove -y bench-vault
	$(eval DEB := $(abspath $(wildcard $(DEB_DIR)/*_$(VERSION)_*.deb)))
	@test -n "$(DEB)" || { echo "No .deb for version $(VERSION) under $(DEB_DIR)/ — run 'make build'"; exit 1; }
	@test $(words $(DEB)) -eq 1 || { echo "Multiple .deb files match version $(VERSION): $(DEB)"; exit 1; }
	@echo "Installing $(DEB)"
	sudo apt install -o APT::Sandbox::User=root -y "$(DEB)"

reinstall: install-host ## Alias for install-host (apt reinstalls/upgrades in place)

uninstall: ## Remove BenchVault from this host
	sudo apt remove -y bench-vault

## --- Publish to the Forgejo package registry of `origin` (auth: fj login) ---

publish: ## Build the bundles, upload them to the Forgejo package registry and link them to the repo
	scripts/publish-packages.sh

publish-only: ## Upload the already-built bundles and link them
	scripts/publish-packages.sh --no-build

publish-link: ## Only (re)link the already-uploaded packages to the repo
	scripts/publish-packages.sh --link-only

## --- Demo screenshots (headless, in Docker — never touches your real library) ---

BIN := $(abspath src-tauri/target/release/benchvault)

shots-image: ## Build the headless screenshot image
	docker build -t bv-shots demo/docker

spike-webgl: shots-image ## Verify WebGL renders and screenshots under Xvfb
	docker run --rm bv-shots

SEED := $(abspath src-tauri/target/release/seed_demo)

seed-bin: ## Build the demo seeder
	cd src-tauri && cargo build --release --bin seed_demo

shots: shots-image ## Seed a demo library in Docker and capture docs/screenshots/
	@test -x "$(BIN)" || { echo "No release binary — run 'make build' first"; exit 1; }
	@test -x "$(SEED)" || { echo "No seeder — run 'make seed-bin' first"; exit 1; }
	docker rm -f bv-shots-run >/dev/null 2>&1 || true
	set -a; [ -f .env ] && . ./.env; set +a; \
	test -n "$$THINGIVERSE_TOKEN" || { echo "THINGIVERSE_TOKEN not set — see README 'Demo screenshots'"; exit 1; }; \
	docker run --name bv-shots-run \
		-e THINGIVERSE_TOKEN \
		-v "$(BIN)":/app/benchvault:ro -v "$(SEED)":/app/seed_demo:ro \
		--entrypoint /spike/run-shots.sh bv-shots
	mkdir -p docs/screenshots
	docker cp bv-shots-run:/out/. docs/screenshots/
	docker rm -f bv-shots-run >/dev/null

spike-tauri: shots-image ## Drive the real binary through tauri-driver
	@test -x "$(BIN)" || { echo "No release binary — run 'make build' first"; exit 1; }
	docker rm -f bv-shots-run >/dev/null 2>&1 || true
	docker run --name bv-shots-run -v "$(BIN)":/app/benchvault:ro \
		--entrypoint /spike/run-tauri-spike.sh bv-shots
	mkdir -p docs/screenshots
	docker cp bv-shots-run:/out/tauri-spike.png docs/screenshots/
	docker rm -f bv-shots-run >/dev/null

## --- Landing page (promo/ is the content, promo/engine renders it) ---

PROMO_IMAGE := benchvault-promo
PROMO_PORT ?= 8888

promo: ## Build the landing page image, with placeholder legal pages
	docker build -q -t $(PROMO_IMAGE) --build-arg ALLOW_PLACEHOLDER_LEGAL=1 promo

promo-up: promo ## Build the landing page and serve it on localhost:8888
	@echo "http://localhost:$(PROMO_PORT)"
	docker run --rm -p 127.0.0.1:$(PROMO_PORT):80 $(PROMO_IMAGE)

promo-shots: shots-image ## Seed a demo library in Docker and capture promo/images/
	@test -x "$(BIN)" || { echo "No release binary — run 'make build' first"; exit 1; }
	@test -x "$(SEED)" || { echo "No seeder — run 'make seed-bin' first"; exit 1; }
	docker rm -f bv-shots-run >/dev/null 2>&1 || true
	set -a; [ -f .env ] && . ./.env; set +a; \
	test -n "$$THINGIVERSE_TOKEN" || { echo "THINGIVERSE_TOKEN not set — see README 'Demo screenshots'"; exit 1; }; \
	docker run --name bv-shots-run \
		-e THINGIVERSE_TOKEN \
		-v "$(BIN)":/usr/bin/benchvault:ro -v "$(SEED)":/app/seed_demo:ro \
		--entrypoint /spike/run-promo-shots.sh bv-shots
	docker cp bv-shots-run:/out/. promo/images/
	docker rm -f bv-shots-run >/dev/null

## --- Frontend only (most invoke() calls fail without the Tauri shell) ---

frontend: ## Frontend-only Vite dev server
	npm run dev

frontend-build: ## tsc -b && vite build (frontend only)
	npm run build

## --- Rust backend (src-tauri/) ---

check: ## cargo check
	cd src-tauri && cargo check

fmt: ## cargo fmt
	cd src-tauri && cargo fmt

clippy: ## cargo clippy
	cd src-tauri && cargo clippy

test: ## cargo test (pass NAME=substr to filter)
	cd src-tauri && cargo test $(NAME)

bindings: ## Regenerate src/lib/bindings.ts from Rust types/commands
	cd src-tauri && cargo run --bin export_bindings

## --- Housekeeping ---

clean: ## Remove build artifacts
	cd src-tauri && cargo clean
	rm -rf dist node_modules/.vite
