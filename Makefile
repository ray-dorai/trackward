.PHONY: build run test compat verify keygen ship init on off doctor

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

init:
	cargo run --release -- init

on:
	cargo run --release -- on

off:
	cargo run --release -- off

doctor:
	cargo run --release -- doctor
