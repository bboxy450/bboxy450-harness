# Copyright 2026 Boxy (bboxy450) and contributors.
# SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
# Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
# License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
# Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
# Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
.PHONY: help test test-ir lock-ir test-formal test-formal-native test-formal-parity check-formal-evidence check-embedded-build smoke-live bench-budgets test-licenses test-secrets
TARGET_DIR ?= target
# Make's abspath treats a path with spaces as a list of paths.
target_dir_arg = '$(subst ','"'"',$(TARGET_DIR))'
absolute_target_dir = $$(case $(target_dir_arg) in (/*) printf '%s' $(target_dir_arg);; (*) printf '%s/%s' "$$PWD" $(target_dir_arg);; esac)

.PHONY: fetch-dream-proof-tools build-dream-proof-tools test-dream-proof-tools
fetch-dream-proof-tools:
	python3 -I scripts/dream-proof-tools.py fetch --target "$(absolute_target_dir)"

build-dream-proof-tools:
	python3 -I scripts/dream-proof-tools.py build --target "$(absolute_target_dir)"

test-dream-proof-tools:
	python3 -I scripts/dream-proof-tools.py check --target "$(absolute_target_dir)"

# WASM plugins (src/plugin.rs): plugins/<name>/ is a cartridge's source, plugins/<name>.wasm the
# bundled build (outside the nested package, so the published crate carries it).
.PHONY: plugins test-plugins
PLUGIN_TARGET ?= $(TARGET_DIR)/plugins
# The built wasm is committed: keep machine paths out of its panic locations.
PLUGIN_ENV = RUSTFLAGS='--remap-path-prefix=$(HOME)=~ --remap-path-prefix=$(CURDIR)=.'
plugins:
	@set -eu; for p in plugins/*/; do n=$$(basename $$p); \
	  $(PLUGIN_ENV) cargo build --quiet --release --target wasm32-unknown-unknown --manifest-path $$p/Cargo.toml --target-dir '$(PLUGIN_TARGET)'; \
	  cp '$(PLUGIN_TARGET)'/wasm32-unknown-unknown/release/bboxy450_harness_plugin_$$n.wasm plugins/$$n.wasm; echo "built plugins/$$n.wasm"; done

test-plugins:
	@set -eu; for p in plugins/*/; do n=$$(basename $$p); \
	  cargo test --quiet --manifest-path $$p/Cargo.toml --target-dir '$(PLUGIN_TARGET)'; \
	  $(PLUGIN_ENV) cargo build --quiet --release --target wasm32-unknown-unknown --manifest-path $$p/Cargo.toml --target-dir '$(PLUGIN_TARGET)'; \
	  cmp '$(PLUGIN_TARGET)'/wasm32-unknown-unknown/release/bboxy450_harness_plugin_$$n.wasm plugins/$$n.wasm \
	    || { echo "plugins/$$n.wasm is stale: run make plugins"; exit 1; }; done
	@set -eu; if [ -f ../../scripts/cache-env.sh ]; then . ../../scripts/cache-env.sh; fi; cargo nextest run --jobs 2 -p bboxy450-harness --lib --target-dir '$(TARGET_DIR)' -E 'test(plugin) | test(imsorrydave) | test(refused)'

test:
	python3 -I scripts/test.py
	$(MAKE) test-gui
	$(MAKE) test-app-packaging
	$(MAKE) smoke-app

help:
	@printf '%s\n' \
	  'make verify-clean-start        Private Codex defaults, CLI/seat, native GUI and Bridge checks' \
	  'make verify-harness-onboarding  Private discovery, setup, installer and user Markdown checks' \
	  'make verify-harness-attachments  Focused private composer, clipboard, ACP and ownership checks' \
	  'make test                       Full unattended unit, integration, formal, GUI and packaging checks' \
	  'make test-licenses              Offline suite policy, source credit and negative controls' \
	  'make plugins / test-plugins     Rebuild bundled WASM plugins / test them and check they are current' \
	  'make check-license-packages     Check actual Cargo package contents without compiling' \
	  'make test-formal                Native Yarn/formal checks and broken controls' \
	  'make test-formal-parity         Native/Java TLC graph and verdict parity' \
	  'make eval-full                  Full-seat eval lane: python_execute, 140 MCP tools, compaction, both wires' \
	  'make land                       Signed rebase, focused gates, source-bound evidence and main push' \
	  'make test-land                  Private controls for formal landing failures' \
	  'make test-native-eval           Confined trials, GUI replay and Python MCP without ACP' \
	  'make eval-native                Live free OpenRouter batch (OPENROUTER_API_KEY)' \
	  'make test-python-execute         Real CPython, commands, current-context MCP and durable recovery' \
	  'make test-python-signatures      Python MCP schema signature regressions; no Rust build' \
	  'make test-loop                   The keep-or-discard loop: every verdict, restart, lock and a worker proposer' \
	  'make fetch-dream-proof-tools    Authenticate seven fixed upstream source archives (HTTPS)' \
	  'make build-dream-proof-tools    Private offline candidate build; refuses unsupported inputs' \
	  'make test-dream-proof-tools     Private source/custody and canonical component checks' \
	  'make verify-gui-polish          Focused MCP output, prompt projection, loader and changed model checks' \
	  'make verify-quiet-code-cards    Focused Python/title/MCP geometry, native raster and embedded lint checks' \
	  'make check-embedded-lints       Strict embedded harness library lint compilation only' \
	  'make check-embedded-build       Strict embedded lint and default/ACP/standalone compile checks' \
	  'make app / app-unsigned         Release app, Apple identity / ad-hoc signed' \
	  'make install                    Apple-signed app into ~/Applications' \
	  'make install-unsigned           Ad-hoc app into target/install-unsigned' \
	  'make install-cli                Link the installed binary if ~/.local/bin exists; no sudo' \
	  'make test-app-packaging         Private launcher, signing and repeated-install checks' \
	  'make smoke-app                  Private replay and hidden native-window startup' \
	  'make test-app-startup-control   Reject the missing title-bar image, then restore' \
	  'make release-dry / release      Signed archive / publish verified main' \
	  'Overrides: TARGET_DIR=... INSTALL_DIR=... UNSIGNED_INSTALL_DIR=...'

.PHONY: check-embedded-lints
check-embedded-lints:
	cargo clippy --offline --locked --jobs 2 --target-dir '$(TARGET_DIR)' --no-default-features --features embedded --lib --no-deps -- -D warnings

check-embedded-build:
	cargo clippy --offline --locked --jobs 2 --target-dir '$(TARGET_DIR)' --no-default-features --features embedded --lib -- -D warnings
	cargo check --offline --locked --jobs 2 --target-dir '$(TARGET_DIR)' --lib
	cargo check --offline --locked --jobs 2 --target-dir '$(TARGET_DIR)' --features acp,standalone --lib --bin bboxy450-harness

test-formal-native:
	FORMAL_OUT="$(absolute_target_dir)/formal/models" cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --test formal_models --test formal_nonvacuity --test reactor_projection
	python3 -I scripts/formal.py --native --target "$(absolute_target_dir)/formal"

test-formal: test-formal-native

test-formal-parity: test-formal-native
	python3 -I scripts/test-formal.py
	python3 -I scripts/formal.py --target "$(absolute_target_dir)/formal"

check-formal-evidence:
	python3 -I scripts/formal.py --target "$(absolute_target_dir)/formal" --verify-evidence

smoke-live:
	python3 -I scripts/smoke-live.py

bench-budgets:
	python3 -I scripts/bench-budgets.py

test-licenses:
	python3 -I scripts/checks.py headers
	python3 -I scripts/suite-licenses.py
	python3 -I scripts/test-suite-licenses.py

.PHONY: check-licenses check-license-packages
check-licenses:
	python3 -I scripts/checks.py headers
	python3 -I scripts/suite-licenses.py

check-license-packages: check-licenses
	python3 -I scripts/suite-licenses.py --packages

test-secrets:
	python3 -I scripts/checks.py secrets

.PHONY: test-gui test-gui-smoke test-gui-lint
test-gui:
	python3 -I tests/gui_gate.py

test-gui-lint:
	CLIPPY_CONF_DIR='$(CURDIR)/src/frontends/gui/lint' cargo clippy --offline --locked --all-features --lib --bin bboxy450-harness -- -D warnings

test-gui-smoke:
	cargo run --offline --locked --features standalone -- gui --replay tests/fixtures/gui/rich-all-items.jsonl --headless --screenshot .bboxy/runs/gui-smoke.png

.PHONY: bench-budgets bench-gui-budget
bench-budgets: bench-gui-budget

bench-gui-budget:
	cargo test --offline --locked --features standalone --test gui_bench -- --ignored --nocapture

# Adapted from bboxy450-term Makefile bundle/release recipes:
# https://github.com/bboxy450/bboxy450-term/blob/main/ATTRIBUTION.md
APP := bboxy450-harness
INSTALL_DIR ?= $(HOME)/Applications
UNSIGNED_INSTALL_DIR ?= $(TARGET_DIR)/install-unsigned
BUNDLE := $(TARGET_DIR)/$(APP).app
DIST_DIR := $(TARGET_DIR)/release-artifacts
APP_VERSION = $(shell python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["package"]["version"])')
ARCHIVE = $(DIST_DIR)/$(APP)-$(APP_VERSION)-macos-arm64.zip
SIGNING_IDENTITY := 3943AF130A015B36824B7FBC86AA672E7B25F3C4
GPG_KEY := 9B07E849480C68328CA20684844ECC0587DE7AB0
REQUIREMENT := identifier "com.bboxy450.harness" and anchor apple generic and certificate leaf[subject.OU] = "UQB3368A84"

.PHONY: test-app-startup-control app-files app app-unsigned install install-unsigned install-cli smoke-app release-dry release test-app-packaging
app-files: check-licenses
	@test "$$(uname -s)" = Darwin || { echo 'macOS is required' >&2; exit 2; }
	cargo build --locked --release --features standalone --target-dir '$(TARGET_DIR)'
	@set -eu; rm -rf '$(BUNDLE)/Contents'; \
	mkdir -p '$(BUNDLE)/Contents/MacOS' '$(BUNDLE)/Contents/Resources'; \
	cp packaging/macos/Info.plist '$(BUNDLE)/Contents/Info.plist'; \
	cp '$(TARGET_DIR)/release/$(APP)' '$(BUNDLE)/Contents/MacOS/$(APP)'; \
	cp packaging/macos/launcher.sh '$(BUNDLE)/Contents/MacOS/launcher'; \
	chmod 755 '$(BUNDLE)/Contents/MacOS/launcher'; \
	cp LICENSE NOTICE ATTRIBUTION.md packaging/macos/bboxy.icns '$(BUNDLE)/Contents/Resources/'; \
	plutil -replace CFBundleShortVersionString -string '$(APP_VERSION)' '$(BUNDLE)/Contents/Info.plist'; \
	plutil -replace CFBundleVersion -string "$$(git rev-list --count HEAD)" '$(BUNDLE)/Contents/Info.plist'; \
	revision=$$(git rev-parse HEAD); \
	git diff --quiet HEAD -- src tests scripts packaging Cargo.toml Cargo.lock Makefile LICENSE NOTICE ATTRIBUTION.md licensing.json README.md || revision="$$revision-dirty"; \
	plutil -insert BBOXYSourceRevision -string "$$revision" '$(BUNDLE)/Contents/Info.plist'; \
	plutil -lint '$(BUNDLE)/Contents/Info.plist'

app: app-files
	@set -eu; security find-identity -v -p codesigning | grep -F '$(SIGNING_IDENTITY)' >/dev/null || { echo 'Approved Apple Development signing identity unavailable' >&2; exit 2; }; \
	codesign --force --sign '$(SIGNING_IDENTITY)' --options runtime --timestamp=none '$(BUNDLE)/Contents/MacOS/$(APP)'; \
	codesign --force --sign '$(SIGNING_IDENTITY)' --requirements '=designated => $(REQUIREMENT)' --options runtime --timestamp=none '$(BUNDLE)'; \
	codesign --verify --strict --verbose=2 '$(BUNDLE)'; printf '%s\n' '$(BUNDLE)'

app-unsigned: app-files
	@set -eu; codesign --force --sign - --timestamp=none '$(BUNDLE)/Contents/MacOS/$(APP)'; \
	codesign --force --sign - --timestamp=none '$(BUNDLE)'; \
	codesign --verify --strict '$(BUNDLE)'; \
	printf '%s\n' 'Test bundle: ad-hoc signature only; no Apple identity or Keychain access.'

# Adapted from bboxy450-term Makefile install_bundle:
# https://github.com/bboxy450/bboxy450-term/blob/main/ATTRIBUTION.md
# Keep the outer .app inode for Dock/Finder aliases and retain previous Contents.
define install_bundle
set -eu; mkdir -p '$(1)'; \
stage=$$(mktemp -d '$(1)/.$(APP)-install.XXXXXX'); \
ditto '$(BUNDLE)' "$$stage/new.app"; codesign --verify --strict "$$stage/new.app"; \
destination='$(1)/$(APP).app'; mkdir -p "$$destination"; \
if [ -d "$$destination/Contents" ]; then mv "$$destination/Contents" "$$stage/previous-Contents"; fi; \
if ! mv "$$stage/new.app/Contents" "$$destination/Contents"; then \
  if [ -d "$$stage/previous-Contents" ]; then mv "$$stage/previous-Contents" "$$destination/Contents"; fi; exit 1; \
fi; \
codesign --verify --strict --verbose=2 "$$destination"; \
printf 'Installed: %s\nPrevious contents, if any: %s\n' "$$destination" "$$stage/previous-Contents"
endef

install: app
	@$(call install_bundle,$(INSTALL_DIR))

install-unsigned: app-unsigned
	@$(call install_bundle,$(UNSIGNED_INSTALL_DIR))

install-cli:
	@set -eu; if [ -d '$(HOME)/.local/bin' ]; then \
	  binary="$$(cd '$(INSTALL_DIR)' && pwd)/$(APP).app/Contents/MacOS/$(APP)"; \
	  test -x "$$binary"; \
	  ln -sfn "$$binary" '$(HOME)/.local/bin/$(APP)'; \
	  printf 'Linked: %s\n' '$(HOME)/.local/bin/$(APP)'; \
	else printf '%s\n' 'Skipped CLI link: ~/.local/bin does not exist.'; fi

test-app-packaging:
	python3 -I tests/app_packaging.py

test-app-startup-control:
	python3 -I scripts/test-startup-control.py

smoke-app: app-unsigned
	python3 -I scripts/smoke-app.py '$(BUNDLE)' '$(TARGET_DIR)/app-smoke'

# Dry runs use ad-hoc signing, so no Apple private key or Keychain is consulted.
# The publishing target rebuilds and signs with the approved Apple identity.
define archive_app
set -eu; test "$$(uname -m)" = arm64 || { echo 'arm64 is required for this release artifact' >&2; exit 2; }; \
mkdir -p '$(DIST_DIR)'; \
ditto -c -k --sequesterRsrc --keepParent '$(BUNDLE)' '$(ARCHIVE)'; \
(cd '$(DIST_DIR)' && shasum -a 256 '$(notdir $(ARCHIVE))' >'$(notdir $(ARCHIVE)).sha256'); \
gpg --batch --yes --local-user '$(GPG_KEY)' --armor --detach-sign '$(ARCHIVE)'; \
gpg --batch --verify '$(ARCHIVE).asc' '$(ARCHIVE)'; \
(cd '$(DIST_DIR)' && shasum -a 256 -c '$(notdir $(ARCHIVE)).sha256'); \
printf 'Signed release artifacts: %s{,.sha256,.asc}\n' '$(ARCHIVE)'
endef

release-dry: app-unsigned
	@$(archive_app)

release: app
	@set -eu; test "$$(gh api user --jq .login)" = bboxy450; \
	test -z "$$(git status --porcelain)"; test "$$(git branch --show-current)" = main; \
	git verify-commit HEAD
	@$(archive_app)
	@set -eu; tag='v$(APP_VERSION)'; \
	git tag -s "$$tag" -m '$(APP) $(APP_VERSION)'; \
	GIT_TERMINAL_PROMPT=0 git push --follow-tags; \
	gh release create "$$tag" --repo bboxy450/bboxy450-harness '$(ARCHIVE)' '$(ARCHIVE).sha256' '$(ARCHIVE).asc' --title '$(APP) $(APP_VERSION)' --notes "Source: https://github.com/bboxy450/bboxy450-harness/commit/$$(git rev-parse HEAD)"

# Bboxy log IR v1: only add, never change or remove (.bboxy/specs/log-ir-v1.md); also run by `make test`.
test-ir:
	python3 -I scripts/ir-compat.py check --require-current
	python3 -I scripts/ir-compat.py control

# Refresh the IR lock after an addition; refused unless the schema is additive over the old lock.
lock-ir:
	UPDATE_GOLDENS=1 cargo test --offline --locked --test protocol_golden schema_and_golden_transcripts -- --exact
	python3 -I scripts/ir-compat.py lock

.PHONY: verify-ir-defaults
verify-ir-defaults:
	cargo test --offline --locked --test acp_controls acp_controls_missing_fields_reject_before_wire -- --exact
	cargo test --offline --locked --lib image_intake_proof_rejects_durable_replay_old_epoch_and_reconnect_challenge
	cargo test --offline --locked --test ir_scan
	$(MAKE) test-ir

.PHONY: verify-gui-polish
verify-gui-polish:
	TARGET_DIR="$(absolute_target_dir)" python3 -I scripts/verify-gui-polish.py

.PHONY: verify-profiles-pending
verify-profiles-pending:
	cargo test --offline --locked --jobs 2 --target-dir '$(TARGET_DIR)' --features embedded --lib gui_polish_pending -- --nocapture
	PROFILES_PENDING_CAPTURE_DIR="$(absolute_target_dir)/profiles-pending/captures" cargo test --offline --locked --jobs 2 --target-dir '$(TARGET_DIR)' --features embedded --test gui_render profiles_pending -- --nocapture
	$(MAKE) check-embedded-lints
	cargo check --offline --locked --jobs 2 --target-dir '$(TARGET_DIR)' --lib

.PHONY: verify-acp-controls
verify-acp-controls:
	TARGET_DIR="$(absolute_target_dir)" python3 -I scripts/test-acp-controls.py

.PHONY: test-acp-steering test-acp-steering-formal
test-rich-scroll:
	cargo test --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --features embedded --lib spring_
	cargo test --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --features embedded --test gui_scroll

test-rich-scroll-formal:
	SCROLL_FORMAL_OUT="$(absolute_target_dir)/scroll/formal" cargo test --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --test formal_models scroll_native
	TARGET_DIR="$(absolute_target_dir)" python3 -I scripts/check-scroll-models.py

.PHONY: test-rich-scroll test-rich-scroll-formal
test-acp-steering:
	cargo test --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --features acp-agent --test acp_agent steering_ -- --test-threads=2

test-acp-steering-formal:
	ACP_STEERING_FORMAL_OUT="$(absolute_target_dir)/acp-steering/formal" cargo test --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --test formal_models acp_steering_native
	TARGET_DIR="$(absolute_target_dir)" python3 -I scripts/check-acp-steering-models.py

.PHONY: verify-harness-card-bounds
verify-harness-card-bounds:
	TARGET_DIR="$(absolute_target_dir)" python3 -I scripts/verify-harness-card-bounds.py

.PHONY: verify-quiet-code-cards
verify-quiet-code-cards:
	TARGET_DIR="$(absolute_target_dir)" python3 -I scripts/verify-quiet-code-cards.py

.PHONY: verify-harness-attachments
verify-harness-attachments:
	TARGET_DIR="$(absolute_target_dir)" python3 -I scripts/verify-harness-attachments.py

.PHONY: verify-harness-onboarding
verify-harness-onboarding:
	TARGET_DIR="$(absolute_target_dir)" python3 -I scripts/verify-harness-onboarding.py

.PHONY: verify-onboarding-routing
verify-onboarding-routing:
	cargo nextest run --offline --locked --jobs 2 --target-dir '$(TARGET_DIR)' -p bboxy450-harness --features standalone --test harness_onboarding -E 'test(onboarding_loader_welcome_routing)'

.PHONY: verify-clean-start
verify-clean-start:
	TARGET_DIR="$(absolute_target_dir)" python3 -I scripts/verify-clean-start.py

.PHONY: prepare-dream-c1-worker test-dream-c1 test-dream-c1-integration
prepare-dream-c1-worker:
	python3 -I tests/fixtures/dream-bootstrap/check.py
	cargo build --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --bin bboxy450-harness
	mkdir -p '$(TARGET_DIR)/dream-c1-native-profile'
	cp '$(TARGET_DIR)/release/bboxy450-harness' '$(TARGET_DIR)/dream-c1-native-profile/worker'
	printf '%s\n' 'dream-bootstrap/1' > '$(TARGET_DIR)/dream-c1-native-profile/bootstrap-support.txt'
	git rev-parse HEAD > '$(TARGET_DIR)/dream-c1-native-profile/source-commit.txt'
	rustc -Vv > '$(TARGET_DIR)/dream-c1-native-profile/compiler.txt'
	shasum -a 256 src/main.rs src/dream/mod.rs src/dream/c1.rs src/dream/bootstrap.rs tests/fixtures/dream-bootstrap/vectors.json tests/dream_c1.rs Cargo.toml Cargo.lock '$(TARGET_DIR)/dream-c1-native-profile/worker' > '$(TARGET_DIR)/dream-c1-native-profile/hashes.txt'
	python3 -I -c 'import hashlib,pathlib,shutil,sys; p=pathlib.Path(sys.argv[1]); h=hashlib.sha256(p.read_bytes()).hexdigest(); d=p.with_name("worker-"+h); shutil.copy2(p,d); print("approved bootstrap artifact",d,h)' '$(TARGET_DIR)/dream-c1-native-profile/worker'

test-dream-c1-integration: prepare-dream-c1-worker
	DREAM_C1_RUNNER="$(absolute_target_dir)/dream-c1-native-profile/worker" cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --features test-fixtures --test dream_c1 $(DREAM_C1_TEST_FILTER) -- --test-threads=1 --nocapture

# Tests that start the approved worker are #[ignore]d everywhere else; run them here, by name.
DREAM_C1_RUNNER_TESTS := bootstrap_process::bootstrap_foreign_closed_writable_and_bad_environment_descriptors_refuse bootstrap_process::bootstrap_lease_eof_after_qualifying_hello_does_not_revoke_matching_start bootstrap_process::bootstrap_malformed_partial_extra_duplicate_and_revoked_permits_refuse_actual_processes bootstrap_process::bootstrap_missing_environment_refuses_approved_ordinary_worker_before_source_or_owner bootstrap_process::bootstrap_parent_unknown_clock_or_stale_binding_closes_actual_birth_without_grant_or_retry bootstrap_process::bootstrap_probe_and_original_nonce_fences_refuse_hostile_start_before_source cancel_after_retained_state_growth_reaps_with_paced_teardown child_declared_storage_overflow_precedes_serde_and_controls_still_settle empty_closed_and_raw_crlf_origins_are_exact foreground_pause_stale_activity_cancel_eof_and_deadline_settle four_ordinary_release_workers_complete_multi_mib_with_independent_control_and_reap hello_precedes_all_source_access_and_private_bootstrap immutable_results_are_never_clobbered large_input_records_heap_rss_and_resource_rejection multiple_pages_preserve_exact_counts_and_order partial_frame_eof_wrong_nonce_and_oversize_settle_as_protocol_failure real_store_multi_mib_ir_and_typed_blob_bundle source_growth_is_source_changed

test-dream-c1: prepare-dream-c1-worker
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --lib dream::bootstrap:: -- --test-threads=1
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --lib dream::c1:: -- --test-threads=1
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --lib dream::fingerprint:: -- --test-threads=1
	DREAM_C1_RUNNER="$(absolute_target_dir)/dream-c1-native-profile/worker" cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --test dream_c1 --test dream_replay --test seat_process --test acp_launch_context -- --test-threads=1 --nocapture
	DREAM_C1_RUNNER="$(absolute_target_dir)/dream-c1-native-profile/worker" cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --test dream_c1 -- --test-threads=1 --nocapture --ignored --exact $(DREAM_C1_RUNNER_TESTS)
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --features test-fixtures --test dream_c1 bootstrap_earliest_gate_bypass_control -- --test-threads=1 --nocapture
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --features test-fixtures --test seat_process dream_c1_retained -- --test-threads=1 --nocapture
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --features test-fixtures --lib frontends::headless::dream_c1_fixture_environment_tests:: -- --test-threads=1
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --lib mcp::source_tests:: -- --test-threads=1
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --features test-fixtures --test mcp_client -- --test-threads=1 --nocapture

.PHONY: test-loop test-python-execute test-python-execute-boundaries check-python-execute test-python-signatures
test-python-signatures:
	python3 -I scripts/test-python-signatures.py

check-python-execute:
	@set -eu; if [ -f ../../scripts/cache-env.sh ]; then . ../../scripts/cache-env.sh; fi; cargo check --offline --locked --jobs 2 -p bboxy450-harness --features acp-agent --lib --target-dir '$(TARGET_DIR)'
.PHONY: test-visual-python smoke-visual-python
smoke-visual-python:
	cargo run --offline --locked -j2 -p bboxy450-harness --target-dir '$(TARGET_DIR)' --features standalone -- gui --replay src/frontends/fixtures/visual-python.jsonl --capture 960x800 --no-chrome --screenshot '$(TARGET_DIR)/visual-python.png'

test-visual-python:
	@set -eu; if [ -f ../../scripts/cache-env.sh ]; then . ../../scripts/cache-env.sh; fi; cargo nextest run --offline --locked --jobs 2 -p bboxy450-harness --features standalone --lib --target-dir '$(TARGET_DIR)' -E 'test(python) | test(artifact_broker) | test(visual_result)'
test-python-execute: test-python-signatures
	@set -eu; if [ -f ../../scripts/cache-env.sh ]; then . ../../scripts/cache-env.sh; fi; cargo nextest run --offline --locked --jobs 2 -p bboxy450-harness --features acp-agent --lib --target-dir '$(TARGET_DIR)' -E 'test(python_execute::tests)'
test-loop:
	@set -eu; if [ -f ../../scripts/cache-env.sh ]; then . ../../scripts/cache-env.sh; fi; cargo nextest run --offline --locked --jobs 2 -p bboxy450-harness --features acp-agent --lib --target-dir '$(TARGET_DIR)' -E 'test(python_execute::tests::loop_)'
test-python-execute-boundaries: test-python-execute
	@set -eu; if [ -f ../../scripts/cache-env.sh ]; then . ../../scripts/cache-env.sh; fi; cargo nextest run --offline --locked --jobs 2 -p bboxy450-harness --features acp-agent,test-fixtures --test mcp_client --test acp_launch_context --target-dir '$(TARGET_DIR)'

.PHONY: eval-full
# The full-seat eval lane, scripted (no network). A seat's BBOXY_* identity must not reach
# it: python_execute would demand that seat's native context. Live models:
# EVAL_LANE=full EVAL_PROVIDER=anthropic EVAL_MODELS=... python3 -I scripts/eval-native.py DIR
eval-full:
	env -u BBOXY_CAPABILITY_FILE -u BBOXY_GENERATION -u BBOXY_SOCK -u BBOXY_RUN_DIR -u BBOXY_ROLE -u BBOXY_SEAT_ID -u BBOXY_PROCESS_GENERATION \
	  cargo nextest run -j2 --target-dir '$(TARGET_DIR)' --features embedded,test-fixtures --test eval_full --no-capture

.PHONY: land test-land
land:
	@set -eu; if [ -f ../../scripts/cache-env.sh ]; then . ../../scripts/cache-env.sh; fi; TARGET_DIR="$(absolute_target_dir)" python3 -I scripts/land.py
test-land:
	python3 -I scripts/test-hardening.py TestStack.test_land_requires_formal_evidence
.PHONY: prepare-dream-read-c-probe test-dream-read-c-preparation test-dream-read-closure-codec
DREAM_READ_C_SOURCE_COMMIT ?= HEAD
prepare-dream-read-c-probe:
	python3 -I tests/fixtures/dream-read/prepare-c-probe.py --target-dir "$(absolute_target_dir)" --source-commit '$(DREAM_READ_C_SOURCE_COMMIT)'
test-dream-read-c-preparation:
	python3 -I tests/fixtures/dream-read/check-c-preparation.py --target-dir "$(absolute_target_dir)"
test-dream-read-closure-codec:
	mkdir -p '$(TARGET_DIR)/dream-read-closure-codec'
	/usr/bin/clang -O2 -std=c11 -Wall -Wextra -Werror tests/fixtures/dream-read/closure-codec-controls.c -o '$(TARGET_DIR)/dream-read-closure-codec/controls'
	python3 -I tests/fixtures/dream-read/check-closure-vectors.py --binary "$(absolute_target_dir)/dream-read-closure-codec/controls"
.PHONY: test-dream-read-private-controls test-dream-read-private-c-controls test-dream-read-failed-stop-formal
test-dream-read-private-c-controls:
	python3 -I tests/fixtures/dream-read/check-private-engine-controls.py --target-dir "$(absolute_target_dir)"
test-dream-read-private-controls: test-dream-read-private-c-controls
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --test dream_read private_candidate_outer_codec_refuses_noncanonical_and_overflow_before_birth -- --exact --test-threads=1 --nocapture
test-dream-read-failed-stop-formal:
	DREAM_FAILED_STOP_FORMAL_OUT="$(absolute_target_dir)/dream-read-failed-stop-formal/models" cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --test formal_models failed_stop_terminal_tests -- --test-threads=1 --nocapture
	python3 -I tests/fixtures/dream-read/check-terminal-models.py --target "$(absolute_target_dir)/dream-read-failed-stop-formal"
.PHONY: test-dream-mcp test-dream-exec-shim
test-dream-exec-shim:
	python3 -I tests/fixtures/dream-read/check-exec-shim.py --target-dir "$(absolute_target_dir)"
DREAM_READ_SOURCES := tests/fixtures/dream-read/check-exec-shim.py tests/fixtures/dream-read/exec-shim-controls.c tests/fixtures/dream-read/exec-shim-tool.c tests/fixtures/dream-read/dream-exec-shim.c tests/fixtures/dream-read/dream-exec-shim.h Makefile src/gateway/mod.rs src/gateway/unix.rs src/engine/mod.rs tests/fixtures/dream-read/closure-codec-controls.c tests/fixtures/dream-read/check-closure-vectors.py tests/fixtures/dream-read/prepare-c-probe.py tests/fixtures/dream-proof-tools/closure-boundary.schema.json tests/fixtures/dream-proof-tools/closure-boundary-vectors.json src/main.rs src/frontends/headless.rs src/dream/mod.rs src/dream/read.rs src/dream/read_wire.rs src/dream/c1_wire.rs src/dream/fingerprint.rs src/dream/entry.rs src/dream/worker.rs src/dream/c1.rs src/dream/bootstrap.rs src/dream/resolve.rs src/dream/trust.rs src/dream/audit.rs src/dream/graph.rs src/dream/recall.rs src/dream/receipt.rs src/dream/projection.rs src/dream/seal.rs tests/fixtures/dream-bootstrap/vectors.json tests/fixtures/dream-read/proof-helper-probe.c tests/fixtures/dream-read/signature-boundary-controls.c tests/fixtures/dream-read/private-input-controls.c tests/fixtures/dream-read/private-engine-controls.c tests/fixtures/dream-read/check-private-engine-controls.py tests/fixtures/dream-read/io-helper.c tests/fixtures/dream-read/root_fixture.rs tests/dream_read.rs Cargo.toml Cargo.lock
.PHONY: prepare-dream-read-worker
prepare-dream-read-worker:
	python3 -I tests/fixtures/dream-bootstrap/check.py
	mkdir -p '$(TARGET_DIR)/dream-read-native-profile'
	python3 -I -c 'import hashlib,json,pathlib,sys; stamp=lambda p:(lambda s:[s.st_dev,s.st_ino,s.st_size,s.st_mtime_ns,s.st_ctime_ns])(p.stat()); pathlib.Path(sys.argv[1]).write_text(json.dumps({n:{"sha256":hashlib.sha256(pathlib.Path(n).read_bytes()).hexdigest(),"stamp":stamp(pathlib.Path(n))} for n in sys.argv[2:]},sort_keys=True))' '$(TARGET_DIR)/dream-read-native-profile/source-input.json' $(DREAM_READ_SOURCES)
	cargo build --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --bin bboxy450-harness
	cp '$(TARGET_DIR)/release/bboxy450-harness' '$(TARGET_DIR)/dream-read-native-profile/worker'
	printf '%s\n' 'dream-bootstrap/1' > '$(TARGET_DIR)/dream-read-native-profile/bootstrap-support.txt'
	git rev-parse HEAD > '$(TARGET_DIR)/dream-read-native-profile/source-commit.txt'
	rustc -Vv > '$(TARGET_DIR)/dream-read-native-profile/compiler.txt'
	python3 -I -c 'import hashlib,pathlib,shutil,sys; p=pathlib.Path(sys.argv[1]); h=hashlib.sha256(p.read_bytes()).hexdigest(); d=p.with_name("worker-"+h); shutil.copy2(p,d); print("approved private read bootstrap artifact",d,h)' '$(TARGET_DIR)/dream-read-native-profile/worker'
	python3 -I -c 'import hashlib,json,os,pathlib,sys; p=pathlib.Path(sys.argv[1]); source=json.loads(p.with_name("source-input.json").read_bytes()); stamp=lambda p:(lambda s:[s.st_dev,s.st_ino,s.st_size,s.st_mtime_ns,s.st_ctime_ns])(p.stat()); digest=lambda p:hashlib.sha256(p.read_bytes()).hexdigest(); assert all(digest(pathlib.Path(n))==v["sha256"] and stamp(pathlib.Path(n))==v["stamp"] for n,v in source.items()),"source changed during ordinary build"; h=digest(p); rows="".join(v["sha256"]+"  "+n+"\n" for n,v in source.items()); source_id=hashlib.sha256(rows.encode()).hexdigest(); root=p.parent/("source-"+source_id); root.mkdir(mode=0o700,exist_ok=True); [( (root/n).parent.mkdir(parents=True,exist_ok=True), (root/n).write_bytes(pathlib.Path(n).read_bytes()), os.chmod(root/n,0o400)) for n in source if not (root/n).exists()]; assert all(digest(root/n)==v["sha256"] for n,v in source.items()),"frozen source differs from compiled input"; p.with_name("source-snapshot.txt").write_text(source_id+"\n"); p.with_name("hashes.txt").write_text(rows+h+"  "+str(p)+"\n")' '$(TARGET_DIR)/dream-read-native-profile/worker'

test-dream-mcp: test-dream-read-closure-codec test-dream-read-private-controls test-dream-exec-shim prepare-dream-read-worker
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --lib dream::read_wire:: -- --test-threads=1
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --lib dream::worker::tests -- --test-threads=1
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --lib prepared_qualification_tests -- --test-threads=1
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --lib selected_helper_process_tests -- --test-threads=1
	cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --lib dream::read::helper_tests -- --test-threads=1
	DREAM_READ_RUNNER="$(absolute_target_dir)/dream-read-native-profile/worker" cargo test --offline --locked --release --jobs 2 --target-dir '$(TARGET_DIR)' --test dream_read --test dream_audit_broken --test dream_trust --test dream_seal --test dream_sinks --test dream_recall -- --test-threads=1 --nocapture

.PHONY: test-native-eval eval-native
test-native-eval: test-python-signatures
	python3 -I scripts/test-eval-ledger.py
	cargo nextest run --offline --locked --jobs 2 --no-default-features --target-dir "$(TARGET_DIR)" --lib -E 'test(frontends::eval::controls) | test(tools::trial_tests) | test(trial_launch_tests) | test(python_execute::tests)'

eval-native:
	python3 -I scripts/eval-native.py "$(TARGET_DIR)"

.PHONY: test-gui-replay-lean
LEAN ?= lean
test-gui-replay-lean:
	"$(LEAN)" verification/GuiReplay.lean
	"$(LEAN)" verification/GuiWindow.lean

.PHONY: test-acp-runtime
test-acp-runtime:
	python3 -I scripts/test-eval-ledger.py
	@set -eu; if [ -f ../../scripts/cache-env.sh ]; then . ../../scripts/cache-env.sh; fi; cargo nextest run --offline --locked --jobs 2 --target-dir '$(TARGET_DIR)' -p bboxy450-harness --features acp-agent,test-fixtures,embedded --test acp_controls --test acp_agent --test mcp_client --test formal_models --lib -E 'binary(acp_controls) | binary(acp_agent) | binary(mcp_client) | test(acp_controls_native_model) | test(provider_retry_models) | test(sql_reads_session_logs) | test(provider::http) | test(frontends::eval)'
	$(MAKE) eval-full
