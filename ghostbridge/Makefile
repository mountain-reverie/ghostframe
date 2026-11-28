.PHONY: archive archive-noweb clean check-dist sync-dist

WEB_SRC = ../ghostframe-web-client/dist
WEB_LOCAL = dist

# For MANUAL use only. Cargo does not call this Makefile any more:
# ghostframe-tsnet/build.rs mirrors the Go sources and the SPA into its
# OUT_DIR and runs `go build` there, so a cargo build never writes into this
# directory. These targets (and `sync-dist`, which `go vet` needs) build in
# place with build.rs's `go build` flags (it also sets GOWORK=off
# and CGO_ENABLED=1, which are the defaults unless the environment says otherwise).
#
# Where the c-archive (and its .h, which go writes beside it) lands.
OUT ?= libghostbridge.a

check-dist:
	@test -f $(WEB_SRC)/index.html || ( \
	  echo "error: ghostframe-web-client/dist not built" >&2; \
	  echo "  ghostbridge //go:embeds the SPA at compile time;" >&2; \
	  echo "  run: just build-web" >&2; \
	  echo "  or:  ci/build-web.sh" >&2; \
	  exit 1 )

# Go's //go:embed does not follow symlinks and does not allow `..` in
# patterns, so we copy the SPA tree into a sibling dist/ that embed can
# read. rsync --delete keeps stale files from accumulating across builds.
sync-dist: check-dist
	@mkdir -p $(WEB_LOCAL)
	@rsync -a --delete $(WEB_SRC)/ $(WEB_LOCAL)/

# The server archive: embeds the SPA, so it needs dist/ built first.
archive: sync-dist
	go build -trimpath -buildvcs=false -mod=readonly -buildmode=c-archive -o $(OUT) .
	# This also generates libghostbridge.h

# The native-client archive. Same tsnet surface, no //go:embed, so no web
# build step -- which is the whole point: `cargo build -p ghostframe-cli`
# used to require a web client build it never serves a byte of. This is what
# ghostframe-tsnet/build.rs builds (from its own mirror) when the `web-embed`
# feature is off.
archive-noweb:
	go build -trimpath -buildvcs=false -mod=readonly -tags noweb -buildmode=c-archive -o $(OUT) .

clean:
	rm -f libghostbridge.a libghostbridge.h
	rm -rf $(WEB_LOCAL)
