.DEFAULT_GOAL := help
.PHONY: help build test lint fmt check install uninstall mcp clean

help: ## List the targets
	@awk -F ':.*## ' '/^[a-z]+:.*## / { printf "  %-10s %s\n", $$1, $$2 }' $(MAKEFILE_LIST)

build: ## Build target/release/ask-chat
	cargo build --release --locked

test: ## Run the tests
	cargo test --locked

lint: ## Check formatting and run clippy
	cargo fmt --check
	cargo clippy --all-targets --locked -- -D warnings

fmt: ## Format the code
	cargo fmt

check: lint test ## Lint and test

install: ## Install ask-chat to ~/.cargo/bin
	cargo install --path . --locked

uninstall: ## Remove the installed binary (keeps the index)
	cargo uninstall ask-chat

mcp: ## Register the installed binary with Claude Code as an MCP server
	claude mcp add --scope user ask-chat -- ask-chat serve

clean: ## Delete build output
	cargo clean
