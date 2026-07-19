.PHONY: build run test verify keygen ship

ship:
	cargo run --release -- ship

build:
	cargo build --release

run:
	cargo run --release -- serve

test:
	cargo test

verify:
	cargo run --release -- verify

keygen:
	cargo run --release -- keygen
