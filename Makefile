.PHONY: build run test compat verify keygen ship

ship:
	cargo run --release -- ship

build:
	cargo build --release

run:
	cargo run --release -- serve

test:
	cargo test

compat:
	tools/compat.sh --latest

verify:
	cargo run --release -- verify

keygen:
	cargo run --release -- keygen
