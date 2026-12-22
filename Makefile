# --- Developer targets (require extra tools) ---

code:
	@echo "third-eye-client: code check\n"
	@rustup update
	@rustup run nightly cargo update
	@rustup run nightly cargo upgrade
	@rustup run nightly cargo machete
	@rustup run nightly cargo audit
	@rustup run nightly cargo deny --log-level error check
	@typos
	@rustup run nightly cargo fmt
	@rustup run nightly cargo fix --allow-dirty --allow-no-vcs --allow-staged
	@rustup run nightly cargo clippy --fix --allow-dirty --allow-staged --all-targets --all-features -- -W clippy::pedantic
	@# Same strict lint as .github/workflows/ci.yml: pedantic warnings fail the build.
	@rustup run nightly cargo clippy --all-targets --all-features -- -W clippy::pedantic -D warnings
	@rustup run nightly cargo test --doc

check: code nextest docs

# Same strict build as .github/workflows/docs.yml, so broken links fail locally first.
# Phony because a docs/ directory exists and would otherwise make this target a no-op.
.PHONY: docs
docs:
	@echo "third-eye-client: docs (mkdocs --strict)\n"
	@uv run --with-requirements docs/requirements.txt mkdocs build --strict --site-dir target/mkdocs-site

# --- Test targets ---

nextest:
	@echo "third-eye-client: test (nextest)\n"
	@rustup run nightly cargo nextest run

test:
	@echo "third-eye-client: test\n"
	@rustup run nightly cargo test

# --- Code coverage ---

nextest-cov:
	@echo "third-eye-client: code coverage (nextest)\n"
	@rustup run nightly cargo llvm-cov --open nextest

test-cov:
	@echo "third-eye-client: code coverage\n"
	@rustup run nightly cargo llvm-cov --open

coverage:
	@echo "third-eye-client: code coverage (lcov)\n"
	@rustup run nightly cargo llvm-cov --lcov --output-path lcov.info nextest
	@echo "Coverage report written to lcov.info"
	
# --- Misc ---

clean:
	cargo clean

upgrade:
	@cargo upgrade --verbose

bump-patch:
	@bash ./scripts/bump_patch_version.sh

open-api:
	@openapi-generator-cli generate -i https://third-eye.marshalling.eu/api/v1/api-doc/openapi.json -g rust -o ./generated --skip-validate-spec
	@# The generator template pins reqwest ^0.12; the client uses 0.13 and the types must match.
	@sed -i.bak 's/^reqwest = { version = "^0.12"/reqwest = { version = "^0.13"/' ./generated/Cargo.toml && rm -f ./generated/Cargo.toml.bak
	@grep -q 'reqwest = { version = "^0.13"' ./generated/Cargo.toml || { echo "generated/Cargo.toml: reqwest patch failed"; exit 1; }

requirements:
	@echo "third-eye-client: requirements\n"
	@rustup update
	@rustup install nightly
	@rustup component add rustc-codegen-cranelift-preview --toolchain nightly
	@cargo install cargo-audit
	@cargo install cargo-deny
	@cargo install cargo-edit
	@cargo install cargo-llvm-cov
	@cargo install cargo-machete
	@cargo install cargo-nextest --locked
	@cargo install typos-cli
	@# openapi-generator-cli (for make open-api) needs Node.js/npm and a Java runtime on PATH.
	@npm install -g @openapitools/openapi-generator-cli
