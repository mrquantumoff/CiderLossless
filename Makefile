.PHONY: all drm engine plugin test fetch-fairplay run clean

all: drm engine plugin

drm:
	$(MAKE) -C drm all

engine: drm
	cd engine && cargo build --release

plugin:
	cd plugin && npm install && npm run build

fetch-fairplay: drm
	./scripts/fetch-fairplay-libs.sh

test: drm
	cd engine && cargo test
	cd plugin && npm run typecheck && npm test

run: drm
	cd engine && cargo run --release

clean:
	$(MAKE) -C drm clean
	cd engine && cargo clean
	rm -rf plugin/dist
