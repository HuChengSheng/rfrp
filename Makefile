RUST_IMAGE ?= rust:1.97-bookworm
IMAGE ?= rfrp
ASSETS := server/src/dashboard/assets

.PHONY: build release web docker client-image server-image

# The committed console bundle also allows a Cargo-only build.
build:
	cargo build --locked --workspace --bins

release:
	cargo build --locked --release --workspace --bins

web:
	docker build --output type=local,dest=$(ASSETS) web

docker: client-image server-image

client-image:
	docker build --build-arg RUST_IMAGE=$(RUST_IMAGE) --target client -t $(IMAGE)-client .

server-image:
	docker build --build-arg RUST_IMAGE=$(RUST_IMAGE) --target server -t $(IMAGE)-server .
