# Zed AL Extension: build system
#
# Usage:
#   make install: build the optimised al-lsp and al-explorer, the WASM extension, copy al-lsp to the extension's work dir (dev/), verify, print status
#   make build    : rebuild everything (all Rust crates + WASM extension + .NET bridges)
#   make rust     : rebuild all Rust crates (native, excludes zed-al)
#   make wasm     : rebuild only the WASM extension (zed-al, wasm32-wasip2)
#   make bridges  : rebuild just .NET bridges
#   make grammar  : regenerate the tree-sitter-al parser sources before a
#                    fresh `tree-sitter build`
#   make language : regenerate only the Zed-facing languages/al package files
#   make record-methods: regenerate the Microsoft-derived Record method catalog
#   make check-record-methods: prove the catalog matches the pinned Microsoft DLL
#   make property-catalog: regenerate the Microsoft-derived property catalog
#   make check-property-catalog: prove the property catalog matches the pinned Microsoft DLL
#   make repro-artifacts: regenerate generated artifacts; fail on any diff (CI drift guard)
#   make live-bc-contracts: strict tenant-backed publish/DAP/snapshot/profiling/symbols profile (the live test run is SKIP)
#   make release-dryrun : release-readiness gate, never publishes (regenerates languages/al in the checkout)
#   make plugin-validate: check the Claude Code plugin under plugin/
#   make clean    : clean all build artifacts

SHELL := /bin/bash
ROOT := $(shell pwd)
# CARGO_TARGET_DIR moves cargo's output, so the install reads from it too.
TARGET_DIR := $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),$(ROOT)/target)
# `make install` builds with the `editor` profile (Cargo.toml): optimised,
# without LTO. `make build` and the tests keep using the debug build.
INSTALL_PROFILE := editor
LSP_BIN := $(TARGET_DIR)/$(INSTALL_PROFILE)/al-lsp
EXPLORER_BIN := $(TARGET_DIR)/$(INSTALL_PROFILE)/al-explorer
# The JSON messages of the semantic al-lsp build. install-files takes the
# bridge directory from the al-semantic build script `out_dir` they name.
# The messages also name the executables, so the install finds them when
# cargo's output directory moves.
INSTALL_BUILD_MESSAGES := $(TARGET_DIR)/$(INSTALL_PROFILE)/al-lsp-build-messages.json
# al-explorer's build messages, read the same way.
EXPLORER_BUILD_MESSAGES := $(TARGET_DIR)/$(INSTALL_PROFILE)/al-explorer-build-messages.json
# al-explorer and the `al` alias for the terminal. al-lsp is copied here too
# for terminal use, but the extension does not look here.
INSTALL_DIR ?= $(HOME)/.local/bin
UNAME_S := $(shell uname -s)
# The text both Windows guards print. A clone of the default branch can carry a
# version that has no release yet, so it names the release tag.
EXT_VERSION := $(shell sed -n 's/^version = "\(.*\)"$$/\1/p' "$(ROOT)/extension.toml" 2>/dev/null | head -1)
WINDOWS_INSTALL_MESSAGE := make install supports Linux and macOS. On Windows, choose a tag with a Windows archive and checksum files at https://github.com/Brad-Fullwood/al.language.zed/releases. Substitute that tag if v$(EXT_VERSION) has no downloads yet (git clone --recurse-submodules --branch v$(EXT_VERSION) https://github.com/Brad-Fullwood/al.language.zed). Skip make install and run zed: install dev extension on that clone. See README, Installation.
# Zed's dev-extension directory is platform-specific: XDG data dir on Linux,
# Application Support on macOS (a supported dev platform per CI/README).
ifeq ($(UNAME_S),Darwin)
ZED_EXT_DIR ?= $(HOME)/Library/Application Support/Zed/extensions/installed
ZED_WORK_DIR ?= $(HOME)/Library/Application Support/Zed/extensions/work/al
else
ZED_EXT_DIR ?= $(or $(XDG_DATA_HOME),$(HOME)/.local/share)/zed/extensions/installed
# The extension's work directory: the extension resolves al-lsp from
# $(ZED_WORK_DIR)/dev first (see Docs/features/language-server.md).
ZED_WORK_DIR ?= $(or $(XDG_DATA_HOME),$(HOME)/.local/share)/zed/extensions/work/al
endif

# .NET bridge projects (quoted for paths with spaces)
ALSEMANTIC_PROJ := "$(ROOT)/crates/al-semantic/bridge/AlBridge.csproj"
WASM_BIN := $(TARGET_DIR)/wasm32-wasip2/release/zed_al.wasm

.PHONY: build install install-build install-lsp install-files install-status print-zed-work-dir dev-setup watch rust wasm bridges grammar language record-methods check-record-methods property-catalog check-property-catalog repro-artifacts shellcheck deny microsoft-contracts live-bc-contracts release-dryrun crates-publish-dryrun plugin-validate plugin-evals clean

# Crates that are NOT published to crates.io (publish = false): the root wasm
# extension plus the binary/harness crates. Everything else under crates/* is a
# publishable library crate.
PUBLISH_EXCLUDE := zed-al al-lsp al-explorer al-protocol al-test-harness

# ── Default: rebuild everything ──────────────────────────────────
build: rust wasm bridges
	@echo ""
	@echo "Build complete. Restart the LSP in Zed to pick up changes."

# ── Install ──────────────────────────────────────────────────────
# `install` builds the optimised al-lsp and al-explorer and the WASM extension,
# copies al-lsp into the extension's managed directory
# ($(ZED_WORK_DIR)/dev, the one place the extension looks), checks what it
# copied against `al-lsp --version`, links the dev extension into Zed and
# prints a status. It is idempotent. It does not build the debug workspace:
# run `make build` for that. The copy and the status run in the recipe, so
# under `make -j` they start only after every build has finished.
install: install-build wasm
	@$(MAKE) --no-print-directory install-files
	@$(MAKE) --no-print-directory install-status

# The optimised binaries `install` copies.
install-build:
	@case "$(UNAME_S)" in MINGW*|MSYS*|CYGWIN*) echo "ERROR: $(WINDOWS_INSTALL_MESSAGE)"; exit 1;; esac
	@echo "=== Building al-lsp (semantic) and al-explorer, profile $(INSTALL_PROFILE) ==="
	@mkdir -p "$(TARGET_DIR)/$(INSTALL_PROFILE)"
	cargo build --profile $(INSTALL_PROFILE) -p al-lsp --bin al-lsp --features semantic --message-format=json-render-diagnostics > "$(INSTALL_BUILD_MESSAGES)"
	cargo build --profile $(INSTALL_PROFILE) -p al-explorer --bin al-explorer --message-format=json-render-diagnostics > "$(EXPLORER_BUILD_MESSAGES)"

# Fast refresh of the semantic al-lsp and al-explorer: rebuild, copy, verify.
install-lsp:
	@echo "=== Rebuild + reinstall semantic al-lsp and al-explorer ==="
	@mkdir -p "$(TARGET_DIR)/$(INSTALL_PROFILE)"
	cargo build --profile $(INSTALL_PROFILE) -p al-lsp --bin al-lsp --features semantic --message-format=json-render-diagnostics > "$(INSTALL_BUILD_MESSAGES)"
	cargo build --profile $(INSTALL_PROFILE) -p al-explorer --bin al-explorer --message-format=json-render-diagnostics > "$(EXPLORER_BUILD_MESSAGES)"
	@$(MAKE) --no-print-directory install-files
	@echo "Restart the AL language server in Zed (or reopen the .al file) to load it."

# Copies are made with `cp -p`: for a dirty tree `al-lsp --version` hashes the
# executable's size and mtime, so a copy must keep both to report the same
# build. al-lsp is COPIED, not symlinked: Cargo uses one target path for the
# default and the semantic build, so a later workspace build can replace a
# linked binary with the stub build. The bridge directory goes next to each
# copy, and al-explorer next to the managed al-lsp, which looks for it there.
#
# The executables are the ones the build messages name. Without messages,
# they are the files under the target directory.
#
# Each destination gets a staging directory beside it. The copies go there,
# the staged al-lsp must answer `--version`, and only then is each file moved
# into place, the bridge first. The recipe runs under `set -e`, so a failed
# copy stops it and leaves the old install. `dev/BUILD` is written last.
#
# The `al` back-compat alias is a copy of al-explorer. It is claimed only when
# the name is free, is a copy of the al-explorer being replaced, or is a
# symlink to $(INSTALL_DIR)/al-explorer or into $(ROOT)/target/ from an older
# install. The check runs before al-explorer is replaced. On machines with
# Microsoft's AL dotnet tool, `al` is Microsoft's altool wrapper and is left
# alone. Use `al-explorer` in scripts.
#
# The install replaces the `bridge` folder beside each al-lsp. An existing
# `bridge` is replaced only when it is a folder that holds AlBridge.dll (an
# earlier install) or an empty folder. Any other `bridge` (a folder with other
# content, a file, a link) stops the install before anything is copied.
# Zed decides whether to refresh index.json from the installed directory's
# mtime. Pulling a newer manifest through a dev link leaves that mtime alone.
install-files:
	@case "$(UNAME_S)" in MINGW*|MSYS*|CYGWIN*) echo "ERROR: $(WINDOWS_INSTALL_MESSAGE)"; exit 1;; esac
	@set -e; \
	 lsp="$(LSP_BIN)"; explorer="$(EXPLORER_BIN)"; \
	 if [ -f "$(INSTALL_BUILD_MESSAGES)" ]; then \
	   x=$$(grep '"reason":"compiler-artifact"' "$(INSTALL_BUILD_MESSAGES)" | grep '"kind":\["bin"\]' | grep '"name":"al-lsp"' | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -1); \
	   if [ -n "$$x" ]; then lsp="$$x"; fi; \
	 fi; \
	 if [ -f "$(EXPLORER_BUILD_MESSAGES)" ]; then \
	   x=$$(grep '"reason":"compiler-artifact"' "$(EXPLORER_BUILD_MESSAGES)" | grep '"kind":\["bin"\]' | grep '"name":"al-explorer"' | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -1); \
	   if [ -n "$$x" ]; then explorer="$$x"; fi; \
	 fi; \
	 [ -x "$$lsp" ] || { echo "ERROR: $$lsp missing, run 'make install-build' first."; exit 1; }; \
	 [ -x "$$explorer" ] || { echo "ERROR: $$explorer missing, run 'make install-build' first."; exit 1; }; \
	 for dest in "$(INSTALL_DIR)" "$(ZED_WORK_DIR)/dev"; do \
	   b="$$dest/bridge"; foreign=0; \
	   if [ -L "$$b" ]; then foreign=1; \
	   elif [ -d "$$b" ]; then \
	     if [ ! -f "$$b/AlBridge.dll" ] && [ -n "$$(ls -A "$$b")" ]; then foreign=1; fi; \
	   elif [ -e "$$b" ]; then foreign=1; \
	   fi; \
	   if [ "$$foreign" = 1 ]; then \
	     echo "ERROR: $$b exists and is not the bridge folder of an earlier 'make install' (a folder that holds AlBridge.dll). The install would replace it, so it stops here. Move $$b away and run the install again, or choose another folder with 'make install INSTALL_DIR=<folder>'. Nothing was installed."; \
	     exit 1; \
	   fi; \
	 done; \
	 mkdir -p "$(INSTALL_DIR)" "$(ZED_WORK_DIR)/dev"; \
	 a="$(INSTALL_DIR)/al"; claim_alias=0; \
	 if [ -L "$$a" ]; then \
	   case "$$(readlink "$$a")" in \
	     "$(INSTALL_DIR)/al-explorer"|"$(ROOT)/target/"*) claim_alias=1;; \
	   esac; \
	 elif [ ! -e "$$a" ]; then claim_alias=1; \
	 elif cmp -s "$$a" "$(INSTALL_DIR)/al-explorer"; then claim_alias=1; \
	 fi; \
	 bdir=""; \
	 if [ -f "$(INSTALL_BUILD_MESSAGES)" ]; then \
	   out=$$(grep '"reason":"build-script-executed"' "$(INSTALL_BUILD_MESSAGES)" | grep '"package_id":"path+file:[^"]*/crates/al-semantic#' | sed -n 's/.*"out_dir":"\([^"]*\)".*/\1/p' | tail -1); \
	   if [ -n "$$out" ] && [ -d "$$out/bridge" ]; then bdir="$$out/bridge"; fi; \
	 fi; \
	 if [ -z "$$bdir" ]; then \
	   n=0; \
	   for d in "$(TARGET_DIR)"/$(INSTALL_PROFILE)/build/al-semantic-*/out/bridge "$(TARGET_DIR)"/$(INSTALL_PROFILE)/build/al-semantic/*/out/bridge; do \
	     if [ -d "$$d" ]; then n=$$((n + 1)); bdir="$$d"; fi; \
	   done; \
	   if [ "$$n" -gt 1 ]; then echo "ERROR: $$n semantic bridge builds under $(TARGET_DIR)/$(INSTALL_PROFILE)/build, and no al-lsp build messages in $(INSTALL_BUILD_MESSAGES) name one. Run 'make install-build' first. Nothing was installed."; exit 1; fi; \
	 fi; \
	 if [ -z "$$bdir" ]; then echo "ERROR: no semantic bridge under $(TARGET_DIR)/$(INSTALL_PROFILE)/build (al-semantic-*/out/bridge or al-semantic/*/out/bridge), run 'make install-build' first. Nothing was installed."; exit 1; fi; \
	 for dest in "$(INSTALL_DIR)" "$(ZED_WORK_DIR)/dev"; do \
	   stage="$$dest/.al-install.tmp"; \
	   rm -rf "$$stage"; mkdir -p "$$stage"; \
	   cp -p "$$lsp" "$$stage/al-lsp"; \
	   cp -p "$$explorer" "$$stage/al-explorer"; \
	   cp -rp "$$bdir" "$$stage/bridge"; \
	   "$$stage/al-lsp" --version >/dev/null || { echo "ERROR: staged $$stage/al-lsp does not run"; exit 1; }; \
	   rm -rf "$$dest/bridge"; mv "$$stage/bridge" "$$dest/bridge"; \
	   mv -f "$$stage/al-lsp" "$$dest/al-lsp"; \
	   mv -f "$$stage/al-explorer" "$$dest/al-explorer"; \
	   rmdir "$$stage"; \
	 done; \
	 if [ "$$claim_alias" = 1 ]; then \
	   rm -f "$$a"; cp -p "$(INSTALL_DIR)/al-explorer" "$$a"; \
	 else \
	   echo "NOTE: $$a is not our alias (likely Microsoft's AL dotnet tool), left untouched."; \
	 fi; \
	 mkdir -p "$(ZED_EXT_DIR)"; \
	 if [ ! -L "$(ZED_EXT_DIR)/al" ] && [ ! -d "$(ZED_EXT_DIR)/al" ]; then \
	   ln -sf "$(ROOT)" "$(ZED_EXT_DIR)/al"; \
	 fi; \
	 stamp=$$("$(INSTALL_DIR)/al-lsp" --version); \
	 [ -n "$$stamp" ] || { echo "ERROR: $(INSTALL_DIR)/al-lsp --version failed"; exit 1; }; \
	 managed=$$("$(ZED_WORK_DIR)/dev/al-lsp" --version); \
	 built=$$("$$lsp" --version); \
	 if [ "$$managed" != "$$stamp" ]; then \
	   echo "ERROR: installed al-lsp reports '$$managed', expected '$$stamp'"; exit 1; fi; \
	 if [ "$$built" != "$$stamp" ]; then \
	   echo "ERROR: $$lsp reports '$$built' but the copy reports '$$stamp'"; exit 1; fi; \
	 printf '%s\n' "$$stamp" > "$(ZED_WORK_DIR)/dev/BUILD"; \
	 index="$(ZED_EXT_DIR)/../index.json"; \
	 if [ -L "$(ZED_EXT_DIR)/al" ] && [ "$(ZED_EXT_DIR)/al" -ef "$(ROOT)" ] \
	    && [ -f "$$index" ] && [ "$(ROOT)/extension.toml" -nt "$$index" ]; then \
	   touch -m "$(ZED_EXT_DIR)"; \
	 fi

# The extension work directory, for the banner of scripts/dev-watch.sh.
print-zed-work-dir:
	@echo "$(ZED_WORK_DIR)"

# The short status `install` ends with. The dotnet check uses the rule the
# toolchain itself applies (crates/al-project/src/toolchain.rs dotnet_program):
# $AL_DOTNET_PATH, else `dotnet` on PATH. It is not a second lookup.
# The dev link check compares canonical paths (pwd -P), so a clone reached
# through a symlinked folder matches.
install-status:
	@echo ""
	@echo "al-lsp:       $(ZED_WORK_DIR)/dev/al-lsp  [$$(cat "$(ZED_WORK_DIR)/dev/BUILD")]"
	@echo "al-lsp (cli): $(INSTALL_DIR)/al-lsp"
	@echo "al-explorer:  $(INSTALL_DIR)/al-explorer"
	@echo "bridge:       $$([ -d "$(ZED_WORK_DIR)/dev/bridge" ] && echo yes || echo no)"
	@echo "dotnet:       $$("$${AL_DOTNET_PATH:-dotnet}" --version >/dev/null 2>&1 && echo yes || echo no)"
	@echo "wasm:         $$([ -f "$(WASM_BIN)" ] && echo built || echo missing)"
	@echo "grammar:      $$([ -f "$(ROOT)/grammars/al.wasm" ] && echo built || echo 'not built yet, Zed builds it when the dev extension installs')"
	@link="$(ZED_EXT_DIR)/al"; \
	 if [ -L "$$link" ]; then \
	   dest=$$(readlink "$$link"); \
	   real=$$(cd "$$link" 2>/dev/null && pwd -P); here=$$(cd "$(ROOT)" && pwd -P); \
	   if [ -n "$$real" ] && [ "$$real" = "$$here" ]; then echo "dev ext link: $$dest"; \
	   else echo "dev ext link: $$dest, points at another clone, not $(ROOT)"; fi; \
	 elif [ -e "$$link" ]; then echo "dev ext link: $$link is not a link to this clone"; \
	 else echo "dev ext link: missing"; fi
	@echo ""
	@echo "Left to do in Zed: the first time, run 'zed: install dev extension' and choose this clone; after a pull, click 'Rebuild' on the AL extension in Zed's Extensions panel so Zed loads the matching extension without wiping $(ZED_WORK_DIR)/dev. If you uninstall and reinstall the dev extension in Zed, run 'make install-files' afterward."

# ── One-shot dev environment setup ───────────────────────────────
# Installs prerequisites, then builds and copies everything. Run once
# on a fresh machine, then use `make watch` while developing.
dev-setup:
	@echo "=== Ensuring prerequisites ==="
	@rustup target add wasm32-wasip2 2>/dev/null || true
	@command -v cargo-watch >/dev/null 2>&1 || { echo "Installing cargo-watch..."; cargo install cargo-watch; }
	@case ":$$PATH:" in *":$(INSTALL_DIR):"*) ;; *) echo "NOTE: $(INSTALL_DIR) is not on your PATH — add it so al-lsp/al-explorer are found.";; esac
	@$(MAKE) install
	@echo ""
	@echo "Dev setup complete. Run 'make watch' to auto-rebuild binaries on every change."

# ── Auto-rebuild on change (always-latest binaries for testing) ──
# Keeps al-lsp, al-explorer and the WASM extension rebuilt as you edit.
# Each rebuild runs `make install-lsp`, which copies the new build into
# $(ZED_WORK_DIR)/dev and $(INSTALL_DIR). Restart the language server in Zed
# to use it.
#   make watch              rebuild al-lsp, al-explorer and the WASM extension
#   make watch ARGS=--bridges   also rebuild the .NET bridges
watch:
	@bash scripts/dev-watch.sh $(ARGS)

# ── Build ALL Rust workspace crates ──────────────────────────────
# al-lsp is built with `--features semantic` so it includes the real in-process
# .NET CLR host (Microsoft.Dynamics CodeAnalysis bridge). Without it, the binary
# links the no-op stub host and every semantic request fails with "Bridge not
# initialized". The rest of the workspace builds without the feature.
rust:
	@echo "=== Building all Rust crates ==="
	cargo build --workspace --exclude zed-al
	@echo "=== Building al-lsp with semantic (.NET CLR) support ==="
	cargo build -p al-lsp --bin al-lsp --features semantic

# ── Build WASM extension ─────────────────────────────────────────
wasm:
	@echo "=== Building WASM extension (zed-al) ==="
	cargo build -p zed-al --target wasm32-wasip2 --release
	@bash scripts/check-zed-wasm-component.sh "$(WASM_BIN)"
	@echo "  zed-al: $(WASM_BIN)"

# ── Build .NET bridges ───────────────────────────────────────────
bridges:
	@echo "=== Building .NET bridges ==="
	@if [ -f $(ALSEMANTIC_PROJ) ]; then \
		dotnet build $(ALSEMANTIC_PROJ) --nologo -v quiet && echo "  AlSemantic: OK"; \
	fi

# ── Regenerate tree-sitter-al parser ─────────────────────────────
# `tree-sitter build --output target/tree-sitter-al.so` from inside
# tree-sitter-al/ fails on a fresh clone because src/grammar.json,
# src/parser.c, src/node-types.json and friends are gitignored in the
# submodule. Run this target first to materialise them; it shells out
# to the al-gen generator, then `tree-sitter generate`.
#
# Requires: tree-sitter CLI on PATH, plus the al-extract step's inputs
# (Microsoft VS Code AL extension assets — see tree-sitter-al/README.md).
grammar:
	@echo "=== Regenerating tree-sitter-al parser sources ==="
	@if [ ! -d tree-sitter-al/generator ]; then \
		echo "ERROR: tree-sitter-al submodule is empty. Run \`git submodule update --init --recursive\` first."; \
		exit 1; \
	fi
	@if ! command -v tree-sitter >/dev/null; then \
		echo "ERROR: tree-sitter CLI not found on PATH. Install: cargo install tree-sitter-cli"; \
		exit 1; \
	fi
	tree-sitter-al/tests/check_cli_version.sh
	cd tree-sitter-al/generator && cargo run --release --bin al-gen
	cd tree-sitter-al && tree-sitter generate
	@echo ""
	@echo "Parser sources regenerated. You can now run:"
	@echo "  cd tree-sitter-al && tree-sitter build --output target/tree-sitter-al.so"

# ── Regenerate only the Zed language package ─────────────────────
# This is intentionally lighter than `make grammar`: it does not need the
# Microsoft AL extension or tree-sitter CLI. Canonical tree-sitter queries are
# copied from tree-sitter-al/queries, and Zed-specific language metadata is
# copied from generator-owned templates under tree-sitter-al/generator.
language:
	@echo "=== Regenerating languages/al from al-gen ==="
	cd tree-sitter-al/generator && cargo run --release --bin al-gen -- --zed-language-only
	@echo "Zed language package regenerated."

# ── Regenerate the Microsoft-derived Record method catalog ───────
record-methods:
	@test -n "$(AL_TOOL_PATH)" || { echo "ERROR: set AL_TOOL_PATH to the Microsoft AL extension's bin/<platform> directory."; exit 2; }
	@test -f "$(AL_TOOL_PATH)/Microsoft.Dynamics.Nav.CodeAnalysis.dll" || { echo "ERROR: Microsoft.Dynamics.Nav.CodeAnalysis.dll not found below AL_TOOL_PATH."; exit 2; }
	cargo run -p al-semantic --features semantic --example export_record_methods -- \
		"$(AL_TOOL_PATH)/Microsoft.Dynamics.Nav.CodeAnalysis.dll" \
		"$(ROOT)/crates/al-syntax/data/record_methods.json"

# Generate beside the checkout and compare bytes so verification neither
# rewrites the working tree nor mistakes another generated-file change for a
# current Record catalog.
check-record-methods:
	@test -n "$(AL_TOOL_PATH)" || { echo "UNAVAILABLE: set AL_TOOL_PATH to the Microsoft AL extension's bin/<platform> directory."; exit 2; }
	@test -f "$(AL_TOOL_PATH)/Microsoft.Dynamics.Nav.CodeAnalysis.dll" || { echo "UNAVAILABLE: Microsoft.Dynamics.Nav.CodeAnalysis.dll not found below AL_TOOL_PATH."; exit 2; }
	@tmp_file=$$(mktemp "$${TMPDIR:-/tmp}/al-record-methods.XXXXXX.json") || exit 1; \
	trap 'rm -f -- "$$tmp_file"' EXIT; \
	if ! cargo run -p al-semantic --features semantic --example export_record_methods -- \
		"$(AL_TOOL_PATH)/Microsoft.Dynamics.Nav.CodeAnalysis.dll" "$$tmp_file"; then \
		echo "ERROR: Record method catalog generation failed."; \
		exit 1; \
	fi; \
	committed="$(ROOT)/crates/al-syntax/data/record_methods.json"; \
	if cmp -s "$$committed" "$$tmp_file"; then \
		echo "Record method catalog matches the Microsoft AL toolchain."; \
	elif [ "$$(grep -v '"toolchainVersion"' "$$committed")" = "$$(grep -v '"toolchainVersion"' "$$tmp_file")" ]; then \
		echo "PROVENANCE DRIFT: the Record method set is identical, but AL_TOOL_PATH is a different toolchain build."; \
		echo "  committed toolchain: $$(sed -n 's/.*"toolchainVersion": "\(.*\)".*/\1/p' "$$committed")"; \
		echo "  measured toolchain:  $$(sed -n 's/.*"toolchainVersion": "\(.*\)".*/\1/p' "$$tmp_file")"; \
		echo "  Point AL_TOOL_PATH at the pinned toolchain, or run 'make record-methods property-catalog' to move the pin deliberately."; \
		exit 1; \
	else \
		echo "DRIFT: crates/al-syntax/data/record_methods.json does not match the Microsoft AL toolchain."; \
		diff -u "$$committed" "$$tmp_file" | head -120; \
		exit 1; \
	fi

# ── Regenerate the Microsoft-derived property catalog ───────
property-catalog:
	@test -n "$(AL_TOOL_PATH)" || { echo "ERROR: set AL_TOOL_PATH to the Microsoft AL extension's bin/<platform> directory."; exit 2; }
	@test -f "$(AL_TOOL_PATH)/Microsoft.Dynamics.Nav.CodeAnalysis.dll" || { echo "ERROR: Microsoft.Dynamics.Nav.CodeAnalysis.dll not found below AL_TOOL_PATH."; exit 2; }
	cargo run -p al-semantic --features semantic --example export_property_catalog -- \
		"$(AL_TOOL_PATH)/Microsoft.Dynamics.Nav.CodeAnalysis.dll" \
		"$(ROOT)/crates/al-syntax/data/property_catalog.json" \
		"$(ROOT)/crates/al-semantic/data/builtin_types.json"

# Generate beside the checkout and compare bytes so verification neither
# rewrites the working tree nor mistakes another generated-file change for a
# current property catalog.
check-property-catalog:
	@test -n "$(AL_TOOL_PATH)" || { echo "UNAVAILABLE: set AL_TOOL_PATH to the Microsoft AL extension's bin/<platform> directory."; exit 2; }
	@test -f "$(AL_TOOL_PATH)/Microsoft.Dynamics.Nav.CodeAnalysis.dll" || { echo "UNAVAILABLE: Microsoft.Dynamics.Nav.CodeAnalysis.dll not found below AL_TOOL_PATH."; exit 2; }
	@tmp_file=$$(mktemp "$${TMPDIR:-/tmp}/al-property-catalog.XXXXXX.json") || exit 1; \
	trap 'rm -f -- "$$tmp_file" "$$tmp_file.types"' EXIT; \
	if ! cargo run -p al-semantic --features semantic --example export_property_catalog -- \
		"$(AL_TOOL_PATH)/Microsoft.Dynamics.Nav.CodeAnalysis.dll" "$$tmp_file" "$$tmp_file.types"; then \
		echo "ERROR: property catalog generation failed."; \
		exit 1; \
	fi; \
	builtins="$(ROOT)/crates/al-semantic/data/builtin_types.json"; \
	committed="$(ROOT)/crates/al-syntax/data/property_catalog.json"; \
	if cmp -s "$$committed" "$$tmp_file" && cmp -s "$$builtins" "$$tmp_file.types"; then \
		echo "Property catalog and built-in signatures match the Microsoft AL toolchain."; \
	elif ! cmp -s <(grep -v '"toolchainVersion"' "$$builtins") <(grep -v '"toolchainVersion"' "$$tmp_file.types"); then \
		echo "DRIFT: the packaged AL built-in types do not match the selected toolchain."; \
		exit 1; \
	elif cmp -s <(grep -v '"toolchainVersion"' "$$committed") <(grep -v '"toolchainVersion"' "$$tmp_file"); then \
		echo "PROVENANCE DRIFT: properties and signatures match, but the AL compiler versions differ."; \
		echo "  committed properties: $$(sed -n 's/.*"toolchainVersion": "\(.*\)".*/\1/p' "$$committed")"; \
		echo "  committed signatures: $$(sed -n 's/.*"toolchainVersion": "\(.*\)".*/\1/p' "$$builtins")"; \
		echo "  measured toolchain:   $$(sed -n 's/.*"toolchainVersion": "\(.*\)".*/\1/p' "$$tmp_file")"; \
		echo "  Point AL_TOOL_PATH at the pinned toolchain, or run 'make record-methods property-catalog' to move the pin deliberately."; \
		exit 1; \
	else \
		echo "DRIFT: crates/al-syntax/data/property_catalog.json does not match the Microsoft AL toolchain."; \
		diff -u "$$committed" "$$tmp_file" | head -120; \
		exit 1; \
	fi

# ── Reproducible generated artifacts (CI drift guard) ────────────
# Prove the committed generated outputs regenerate with NO diff. On success the
# working tree stays clean (regeneration is byte-identical); on drift it exits
# non-zero and leaves the regenerated files for inspection — run `make language`
# and commit. gen-zed-index has no committed baseline in this repo (the
# editor-e2e harness generates it on demand into target/), so the index is only
# checked for determinism; the committed-artifact diff target is languages/al.
repro-artifacts:
	@echo "=== Reproducible-artifact check ==="
	@if [ -n "$$(git status --porcelain -- languages/)" ]; then \
		echo "ERROR: commit or stash languages/ first, this target regenerates it in place"; \
		git status --short -- languages/; \
		exit 1; \
	fi
	@echo "--- regenerate languages/al + diff (make language) ---"
	@$(MAKE) --no-print-directory language
	@if git diff --quiet -- languages/; then \
		echo "  languages/al: reproducible (matches committed)"; \
	else \
		echo "DRIFT: languages/al differs from generator output — run 'make language' and commit:"; \
		git --no-pager diff --stat -- languages/; \
		exit 1; \
	fi
	@echo "--- gen-zed-index determinism ---"
	@mkdir -p target
	@cargo run -q -p al-test-harness --bin gen-zed-index -- "$(ROOT)" > target/zed-index.a.json
	@cargo run -q -p al-test-harness --bin gen-zed-index -- "$(ROOT)" > target/zed-index.b.json
	@if diff -q target/zed-index.a.json target/zed-index.b.json >/dev/null; then \
		echo "  zed-index.json: deterministic"; \
	else \
		echo "NONDETERMINISTIC: gen-zed-index output varies between runs"; \
		diff -u target/zed-index.a.json target/zed-index.b.json | head -40; \
		exit 1; \
	fi
	@echo "Reproducible-artifact check passed."

# ShellCheck over the same file set as the `test` job in .github/workflows/ci.yml.
# CI installs shellcheck; locally it may be absent, so say so rather than
# reporting a pass the tool never produced.
shellcheck:
	@if command -v shellcheck >/dev/null 2>&1; then \
		shellcheck \
			scripts/*.sh \
			plugin/scripts/*.sh \
			plugin/tests/*.sh \
			plugin/evals/*.sh \
			crates/al-test-harness/editor-e2e/*.sh \
			crates/al-test-harness/editor-e2e/container/*.sh \
			tree-sitter-al/tests/*.sh \
		&& echo "  shellcheck: OK"; \
	else \
		echo "  SKIPPED: shellcheck is not installed — CI still runs it (see ci.yml). Install it with your package manager."; \
	fi

# The deny.toml license, advisory, source and banned-crate policy, matching the
# `cargo-deny` job in .github/workflows/ci.yml. zed-al is included deliberately.
deny:
	@if command -v cargo-deny >/dev/null 2>&1; then \
		bash scripts/check-dependency-policy.sh; \
	else \
		echo "  SKIPPED: cargo-deny is not installed — CI still runs it (see ci.yml). Install it with 'cargo install cargo-deny --locked'."; \
	fi

# ── Microsoft toolchain contract profile ─────────────────────────
# This profile is deliberately strict: an absent compiler, bridge, or coherent
# dependency package cache is UNAVAILABLE/non-zero, never a successful skipped
# test. The individual Rust tests are `#[ignore]` in self-contained runs and
# execute only through this explicit external-contract gate.
#
# Supported toolchain: the build pinned in crates/al-syntax/data/record_methods.json
# (AL 18.1.2842859 today, the Cursor extension bin/ directory). The profile passed
# on it on 2026-10-27. On another build check-record-methods stops with PROVENANCE
# DRIFT. Move the pin with 'make record-methods property-catalog' for that build.
microsoft-contracts:
	@echo "=== Microsoft AL toolchain contract profile ==="
	@if [ -z "$$AL_TOOL_PATH" ] || [ ! -f "$$AL_TOOL_PATH/alc.dll" ] || [ ! -f "$$AL_TOOL_PATH/Microsoft.Dynamics.Nav.CodeAnalysis.dll" ]; then \
		echo "UNAVAILABLE: AL_TOOL_PATH must contain alc.dll and Microsoft.Dynamics.Nav.CodeAnalysis.dll"; \
		exit 2; \
	fi
	@if ! command -v dotnet >/dev/null 2>&1 || ! dotnet --version >/dev/null 2>&1; then \
		echo "UNAVAILABLE: a working dotnet host is required"; \
		exit 2; \
	fi
	@if [ -z "$$AL_PACKAGE_CACHE_PATH" ] || [ ! -d "$$AL_PACKAGE_CACHE_PATH" ]; then \
		echo "UNAVAILABLE: AL_PACKAGE_CACHE_PATH must name a coherent dependency package directory"; \
		exit 2; \
	fi
	@$(MAKE) --no-print-directory check-record-methods
	@$(MAKE) --no-print-directory check-property-catalog
	cargo build -p al-lsp --bin al-lsp --features semantic
	cargo build -p al-explorer --bin al-explorer
	cargo test -p al-semantic --features semantic --test live_bridge -- --ignored --nocapture
	cargo test -p al-semantic --features semantic --test live_bridge_disk -- --ignored --nocapture
	cargo test -p al-lsp --features semantic --test semantic_restart -- --ignored --nocapture
	cargo test -p al-test-harness --test semantic_bridge -- --ignored --nocapture
	cargo test -p al-test-harness --test save_diagnostics -- --ignored --nocapture
	cargo test -p al-test-harness --test pack_native_validate -- --ignored --nocapture
	cargo test -p al-test-harness --test emit_differential -- --ignored --nocapture
	cargo test -p al-test-harness --test zed_simulation builtin -- --include-ignored --nocapture --test-threads=1
	cargo test -p al-test-harness --test scaffold_templates_alc -- --ignored --nocapture
	@echo "Microsoft AL toolchain contract profile passed."

# ── Live Business Central contract profile ───────────────────────
# Strict external-service gate. The default repository fixture derives the
# project/test/breakpoint contract; missing tenant/environment/version/token
# inputs are UNAVAILABLE/non-zero, and the ignored Rust integration test is
# never counted as passed by the self-contained suite.
live-bc-contracts:
	@bash scripts/live-bc-contracts.sh

# ── Release readiness dry-run (never publishes) ───────────────────
# Runs the self-contained gates a release would, without uploading anything:
# grammar/generator/corpus/package checks, repository and generated-artifact
# invariants, ShellCheck, the release and dev-install script tests, formatting
# and clippy, the benchmark harness and the perf bench, the cargo-deny and
# cargo-machete dependency policy, native and WASM builds, host/WASM-extension
# tests, the full native workspace test suite, the semantic-feature clippy and
# tests, local package-manifest audits, the plugin validation and rustdoc with
# warnings denied. Step 11 runs `make language`, which regenerates languages/al
# in the checkout, so start from a clean languages/ directory.
#
# A tag push also waits for the whole CI workflow to conclude successfully
# (check-release-hygiene.sh --require-ci). This target does not run these parts
# of CI or release.yml:
#   - the glibc floor cross build (CI job `linux-glibc-floor`, which needs `cross`
#     and a container engine)
#   - the macOS leg of the `ci` job and the `windows-native` job
#   - the semantic builds on macOS and Windows (CI job `semantic-other-os`)
#   - the release packaging steps in release.yml
# ShellCheck, cargo-deny and cargo-machete are skipped with a printed note when
# the tool is not installed locally. CI installs them, so a skip here is not a pass there.
# Profiles needing a proprietary Microsoft extension, `alc`, or live Business
# Central remain explicit environment-gated checks in Docs/testing-guide.md.
# The separate `crates-publish-dryrun` target is the strict registry-resolution
# gate and never converts a blocked dependency into success.
release-dryrun:
	@echo "=== Release dry-run (nothing is published, step 11 regenerates languages/al) ==="
	@echo "--- 1/22 grammar crate tests ---"
	cd tree-sitter-al && cargo test --all-targets
	@echo "--- 2/22 grammar generator tests ---"
	cd tree-sitter-al && cargo test --manifest-path generator/Cargo.toml --all-targets
	@echo "--- 3/22 focused grammar fixtures + pinned repository corpus ---"
	tree-sitter-al/tests/run_repo_tests.sh
	AL_CORPUS_DIR="$(CURDIR)/tree-sitter-al/tests/.repos" \
		cargo test -p al-syntax --test corpus_transforms -- --ignored --nocapture
	@echo "--- 4/22 grammar package manifest ---"
	cd tree-sitter-al && cargo package --list
	@echo "--- 5/22 repo-slug consistency ---"
	@bash scripts/check-repo-consistency.sh
	@bash scripts/test-use-api.sh
	@echo "--- 6/22 ShellCheck over the shipped shell scripts ---"
	@$(MAKE) --no-print-directory shellcheck
	@echo "--- 7/22 stale crates/<name> doc references ---"
	@bash scripts/check-doc-paths.sh
	@echo "--- 8/22 release hygiene (versions / submodule / grammar rev / generated assets) ---"
	@bash scripts/check-release-hygiene.sh
	@echo "--- 9/22 release script tests ---"
	@bash scripts/test-release-scripts.sh
	@echo "--- 10/22 dev-install script tests ---"
	@bash scripts/test-dev-install.sh
	@echo "--- 11/22 reproducible generated artifacts ---"
	@$(MAKE) --no-print-directory repro-artifacts
	@echo "--- 12/22 formatting + clippy + benchmark harness contracts ---"
	cargo fmt --all -- --check
	cargo clippy --workspace --exclude zed-al --all-targets -- -D warnings
	cargo clippy -p zed-al --all-targets -- -D warnings
	python3 -m unittest discover -s benchmarks/scripts -p 'test_*_bench.py'
	@echo "--- 13/22 dependency policy (cargo-deny) ---"
	@$(MAKE) --no-print-directory deny
	@echo "--- 14/22 unused dependencies (cargo-machete) ---"
	@if command -v cargo-machete >/dev/null 2>&1; then \
		cargo machete; \
	else \
		echo "  SKIPPED: cargo-machete is not installed. CI still runs it (see ci.yml). Install it with 'cargo install cargo-machete --version 0.9.2 --locked'."; \
	fi
	@echo "--- 15/22 build workspace (excl zed-al) + real semantic al-lsp ---"
	cargo build --workspace --exclude zed-al
	cargo build -p al-lsp --bin al-lsp --features semantic
	@echo "--- 16/22 test workspace (excl zed-al) ---"
	cargo test --workspace --exclude zed-al
	@echo "--- 17/22 semantic-feature clippy + tests (the unsafe CLR FFI) ---"
	cargo clippy -p al-semantic -p al-lsp --features semantic --all-targets -- -D warnings
	cargo test -p al-semantic --features semantic
	@echo "--- 18/22 test + build the actual Zed extension ---"
	cargo test -p zed-al
	cargo build -p zed-al --target wasm32-wasip2 --release
	@bash scripts/check-zed-wasm-component.sh "$(WASM_BIN)"
	@echo "--- 19/22 perf bench (CI timing arguments) ---"
	cargo bench -p al-lsp --bench perf -- --warm-up-time 0.1 --measurement-time 0.2 --sample-size 10
	@echo "--- 20/22 local package-manifest audit for publishable crates ---"
	@fail=0; \
	for dir in crates/*/; do \
		f="$$dir/Cargo.toml"; \
		[ -f "$$f" ] || continue; \
		name=$$(awk -F'"' '/^name[[:space:]]*=/{print $$2; exit}' "$$f"); \
		case " $(PUBLISH_EXCLUDE) " in *" $$name "*) continue;; esac; \
		grep -Eq '^publish[[:space:]]*=[[:space:]]*false' "$$f" && continue; \
		out=$$(cargo package --list --allow-dirty -p "$$name" 2>&1); \
		if [ $$? -eq 0 ]; then \
			echo "  $$name: OK (package manifest)"; \
		else \
			echo "  $$name: FAILED"; echo "$$out" | tail -8; fail=1; \
		fi; \
	done; \
	[ $$fail -eq 0 ] || { echo "release-dryrun: a crate package manifest is invalid"; exit 1; }
	@echo "--- 21/22 Claude Code plugin validation ---"
	@$(MAKE) --no-print-directory plugin-validate
	@echo "--- 22/22 rustdoc with warnings denied ---"
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --exclude zed-al --no-deps
	@echo ""
	@echo "Release dry-run complete (nothing published)."

# Strict crates.io resolution gate. This is deliberately separate from the Zed
# extension release: before the first dependency-ordered library publication,
# registry resolution is expected to fail, and that failure must stay visible.
crates-publish-dryrun:
	@echo "=== Strict crates.io publish dry-run (read-only) ==="
	@fail=0; \
	for dir in crates/*/; do \
		f="$$dir/Cargo.toml"; \
		[ -f "$$f" ] || continue; \
		name=$$(awk -F'"' '/^name[[:space:]]*=/{print $$2; exit}' "$$f"); \
		case " $(PUBLISH_EXCLUDE) " in *" $$name "*) continue;; esac; \
		grep -Eq '^publish[[:space:]]*=[[:space:]]*false' "$$f" && continue; \
		if cargo publish --dry-run --no-verify -p "$$name"; then \
			echo "  $$name: OK (registry dry-run)"; \
		else \
			echo "  $$name: FAILED/BLOCKED"; fail=1; \
		fi; \
	done; \
	[ $$fail -eq 0 ] || { echo "crates-publish-dryrun: registry readiness is not green"; exit 1; }

# ── Claude Code plugin ───────────────────────────────────────────
# Manifest JSON validity, shellcheck on plugin/scripts/*.sh, and a name plus a
# description in the frontmatter of every skill and agent.
plugin-validate:
	@bash scripts/check-plugin.sh

# Ground-truth checks for the plugin's skills, against al-explorer directly:
# no LLM involved. Needs a built al-explorer on PATH or at
# target/release/al-explorer (build it first with `make rust` or `cargo build
# --release -p al-explorer`); a case reports itself skipped, not failed, when
# neither is found.
plugin-evals:
	@bash plugin/evals/run.sh

# ── Clean ────────────────────────────────────────────────────────
clean:
	cargo clean
	@# `dotnet clean` is best-effort: on a machine without a dotnet install,
	@# invoking it at all fails with exit 127 (stderr suppression alone does
	@# not change that), which would abort this target after `cargo clean`
	@# already ran. Skip it outright when there's no `dotnet` on PATH, and
	@# don't let a clean failure (bad project state, etc.) abort either.
	@if [ -f $(ALSEMANTIC_PROJ) ] && command -v dotnet >/dev/null 2>&1; then \
		dotnet clean $(ALSEMANTIC_PROJ) --nologo -v quiet 2>/dev/null || true; \
	fi
	@echo "Clean complete."
