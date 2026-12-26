# GNU Make 3.81+ and a POSIX shell. Run from the repository root (or make -C DIR).
.DEFAULT_GOAL := build
SHELL := /bin/sh
# Feature builds and CLI fixtures share target/debug/x402_treazury.
.NOTPARALLEL:

PYTHON ?= python3
PROFILE ?= release
TEST_THREADS ?= 8
LIFECYCLE_DIAGNOSTICS ?=
TEST_ARGS ?= --test-threads='$(TEST_THREADS)'
COMPLEXITY_BASE_REF ?= main
override COMPAT_TESTS := sdk_compat payments server crypto_vectors

# Read the shared pin only for commands that need an exact Rust version.
define read_toolchain_pin
version=$$(sed -n 's/^channel = "\(.*\)"$$/\1/p' scripts/rust-toolchain-pin.toml); \
[ -n "$$version" ] || { echo 'Missing pinned Rust toolchain' >&2; exit 1; };
endef

# Resolve protoc only when executing an application Cargo command. Keep failures
# in the assignment visible; an empty/failed helper must never use system protoc.
define application_cargo
set -eu; \
PROTOC=$$(cargo run --quiet --locked --manifest-path tools/protoc/Cargo.toml); \
export PROTOC; \
exec $(3) $(if $(filter test,$(1)),scripts/test-runner.sh --cargo) cargo $(1) --locked --manifest-path Cargo.toml $(2)
endef

# Make owns build profile selection. Do not allow extra flags to turn build-dev
# into a release build (or override PROFILE) while retaining its incremental mode.
define build_arguments
set -eu; set -- $(CARGO_ARGS); \
for arg do \
	case "$$arg" in \
		--) break ;; \
		--release|-r|--profile|--profile=*) \
			echo 'Select the build profile with PROFILE=NAME or make build-dev.' >&2; exit 2 ;; \
	esac; \
done;
endef

.PHONY: build build-dev test check cargo-check run clippy fmt fmt-check toolchain toolchain-version \
        check-static check-clippy check-compat check-default check-default-remaining check-proving \
        check-lifecycle check-codec \
        coverage coverage-condition coverage-condition-financial coverage-branch coverage-proving coverage-consensus help

build:
	@$(build_arguments) \
	export CARGO_INCREMENTAL=0; \
	$(call application_cargo,build,--profile '$(PROFILE)' "$$@")

build-dev:
	@$(build_arguments) \
	export CARGO_INCREMENTAL=1; \
	$(call application_cargo,build,--profile dev "$$@")

# CARGO_ARGS replaces the default selection, allowing focused --test/--lib runs.
test clippy: CARGO_ARGS ?= --all-targets

test:
	@$(call application_cargo,test,$(CARGO_ARGS) -- $(TEST_ARGS))

cargo-check:
	@$(call application_cargo,check,$(CARGO_ARGS))

run:
	@$(call application_cargo,run,$(CARGO_ARGS))

clippy:
	@$(call application_cargo,clippy,$(CARGO_ARGS) -- -D warnings)

fmt:
	cargo fmt

fmt-check:
	cargo fmt --check

toolchain:
	@set -eu; \
	$(read_toolchain_pin) \
	for tool in rustc cargo; do \
		actual=$$("$$tool" --version); \
		case "$$actual" in \
			"$$tool $$version "*) ;; \
			*) echo "Toolchain mismatch: expected $$tool $$version; found $$actual. Select the pinned toolchain and try again." >&2; exit 1 ;; \
		esac; \
	done

toolchain-version:
	@set -eu; \
	$(read_toolchain_pin) \
	printf '%s\n' "$$version"

# Each stage is independently callable for focused validation and continuation.
# Separate recursive calls preserve fail-fast behavior even with make -k.
# Fixed selections are independent of CARGO_ARGS and TEST_ARGS.
check:
	$(MAKE) check-static
	$(MAKE) check-clippy
	$(MAKE) check-compat
	$(MAKE) check-default-remaining
	$(MAKE) check-proving
	$(MAKE) check-lifecycle
	$(MAKE) check-codec

check-static:
	cargo fmt --check
	scripts/tests/coverage.sh
	$(PYTHON) -m unittest discover -s scripts/tests -p 'test_*.py'
	scripts/test-runner.sh --cargo cargo test --locked -p treazury-complexity --target-dir target
	$(PYTHON) scripts/complexity.py --base '$(COMPLEXITY_BASE_REF)'
	$(PYTHON) vendor/verify.py
	$(PYTHON) vendor/verify_pepper.py

check-clippy:
	@$(call application_cargo,check,--lib --bins --message-format=json,$(PYTHON) scripts/check_warnings.py)
	@$(call application_cargo,clippy,--all-targets --features zcash-regtest --message-format=json -- -D warnings,$(PYTHON) scripts/check_warnings.py)

check-compat:
	$(PYTHON) vendor/verify_pepper.py
	@$(call application_cargo,test,$(foreach name,$(COMPAT_TESTS),--test $(name)) -- --test-threads='$(TEST_THREADS)')

check-default:
	@$(call application_cargo,test,--all-targets -- --test-threads='$(TEST_THREADS)')

# Explicit continuation after still-valid compatibility evidence, also used by check.
check-default-remaining:
	@$(call application_cargo,test,-- --test-threads='$(TEST_THREADS)',$(PYTHON) scripts/default_targets.py $(foreach name,$(COMPAT_TESTS),--compat $(name)) --)

check-proving:
	@export CARGO_PROFILE_TEST_OPT_LEVEL=2; \
	$(call application_cargo,test,--features zcash-testutils --lib treasury::send::proving_tests -- --test-threads=1,$(PYTHON) scripts/require_passed.py)
	@export CARGO_PROFILE_TEST_OPT_LEVEL=2; \
	$(call application_cargo,test,--features zcash-testutils --lib treasury::balances::tests -- --test-threads=1,$(PYTHON) scripts/require_passed.py)
	@export CARGO_PROFILE_TEST_OPT_LEVEL=2; \
	$(call application_cargo,test,--features zcash-testutils --lib treasury::fee_preview::tests -- --test-threads=1,$(PYTHON) scripts/require_passed.py)
	@export CARGO_PROFILE_TEST_OPT_LEVEL=2; \
	$(call application_cargo,test,--features zcash-testutils --lib treasury::notes::tests::sdk -- --test-threads=1,$(PYTHON) scripts/require_passed.py)
	@export CARGO_PROFILE_TEST_OPT_LEVEL=2; \
	$(call application_cargo,test,--features zcash-testutils --lib treasury::send::native_output_tests -- --test-threads=1,$(PYTHON) scripts/require_passed.py)

check-lifecycle:
ifeq ($(strip $(LIFECYCLE_DIAGNOSTICS)),)
	@export CARGO_PROFILE_TEST_OPT_LEVEL=2; \
	$(call application_cargo,test,--features zcash-testutils --lib treasury::lifecycle_tests -- --test-threads='$(TEST_THREADS)' --nocapture,$(PYTHON) scripts/require_passed.py)
else
	@export CARGO_PROFILE_TEST_OPT_LEVEL=2; \
	$(call application_cargo,test,--features zcash-testutils --lib --no-run --message-format=json,$(PYTHON) scripts/diagnose-treasury-sync.py --lifecycle '$(LIFECYCLE_DIAGNOSTICS)/build.jsonl' '$(LIFECYCLE_DIAGNOSTICS)' --build-command)
endif

check-codec:
	@export CARGO_PROFILE_TEST_OPT_LEVEL=2; \
	$(call application_cargo,test,--features zcash-testutils --lib synthetic_address_codec_is_scoped_to_its_test_client -- --test-threads=1,$(PYTHON) scripts/require_passed.py)

# Complex report publication remains in an internal helper. Nightly branch
# coverage can select a different toolchain from default coverage.
coverage:
	TEST_THREADS='$(TEST_THREADS)' scripts/coverage.sh

coverage-condition:
	TEST_THREADS='$(TEST_THREADS)' scripts/coverage.sh --condition

coverage-condition-financial:
	TEST_THREADS='$(TEST_THREADS)' scripts/coverage.sh --condition-financial

coverage-branch:
	TEST_THREADS='$(TEST_THREADS)' scripts/coverage.sh --branch

coverage-proving:
	scripts/coverage.sh --proving

coverage-consensus:
	@set -eu; test -n '$(TEST)' || { echo 'Usage: make coverage-consensus TEST=NAME' >&2; exit 2; }; \
	scripts/coverage.sh --consensus '$(TEST)'

help:
	@printf '%s\n' \
	  'make / make build       Release build, incremental disabled (PROFILE=NAME to change)' \
	  'make build-dev          Incremental development build' \
	  'make test               All default test targets (TEST_THREADS=8 by default)' \
	  'make check              All check stages in the order below' \
	  'make check-static       Format, tooling, complexity and provenance' \
	  'make check-clippy       Production compiler warnings and all-target zcash-regtest Clippy' \
	  'make check-compat       SDK wallet, payment, MCP and crypto integration tests' \
	  'make check-default      All default application test targets' \
	  'make check-default-remaining Default targets excluding check-compat integrations' \
	  'make check-proving      Treasury proving, balances, fees, notes, and outputs' \
	  'make check-lifecycle    Synthetic treasury lifecycle tests' \
	  'make check-codec        Synthetic address-codec isolation test' \
	  'make cargo-check        Fast Cargo compilation check' \
	  'make run                Run the application or an example (CARGO_ARGS)' \
	  'make clippy             Clippy, warnings denied' \
	  'make fmt / fmt-check    Apply / check formatting' \
	  'make toolchain          Verify pinned Rust and Cargo' \
	  'make coverage           Default coverage report' \
	  'make coverage-condition Pinned condition analysis of default suite' \
	  'make coverage-condition-financial Focused condition financial supplement' \
	  'make coverage-branch    Nightly branch coverage' \
	  'make coverage-proving   Selected synthetic proving coverage' \
	  'make coverage-consensus TEST=NAME  One named consensus test' \
	  '' \
	  'CARGO_ARGS replaces target defaults; TEST_ARGS replaces test harness defaults.' \
	  'Example: make test CARGO_ARGS="--test payments" TEST_ARGS="case_name --exact --test-threads=1"' \
	  'See scripts/README.md for prerequisites, quoting and optional qualification.'
