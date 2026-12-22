# termtools: personal CLI tools, installed FIRST on PATH so they can shadow anything.
OVERLAY_ROOT ?= $(HOME)/.local/overlay
OVERLAY_BIN  := $(OVERLAY_ROOT)/bin
RUST_BINS    := $(patsubst rust/crates/%/src/main.rs,%,$(wildcard rust/crates/*/src/main.rs))

.PHONY: install go rust test lint clean list
install: go rust ## build + install everything into the overlay
	@echo "installed to $(OVERLAY_BIN)"

go:
	@mkdir -p $(OVERLAY_BIN)
	cd go && GOBIN=$(OVERLAY_BIN) go install ./cmd/...

rust:
	@mkdir -p $(OVERLAY_BIN)
	@for c in $(RUST_BINS); do \
	  cargo install --quiet --path rust/crates/$$c --root $(OVERLAY_ROOT) --force || exit 1; done

test:
	cd go && go test ./...
	cargo test --manifest-path rust/Cargo.toml

lint:
	cd go && go vet ./... && golangci-lint run ./...
	cargo clippy --manifest-path rust/Cargo.toml -- -D warnings

list: ## what's in the overlay
	@ls -1 $(OVERLAY_BIN) 2>/dev/null || true

clean:
	cargo clean --manifest-path rust/Cargo.toml
