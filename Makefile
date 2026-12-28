# Builds Elma, and installs it with its man page and themes:
#
#     make && sudo make install
#
# Set PREFIX to install somewhere else, and DESTDIR to stage a package.

PREFIX ?= /usr/local
CARGO ?= cargo
CARGO_TARGET_DIR ?= target

BINDIR = $(DESTDIR)$(PREFIX)/bin
MANDIR = $(DESTDIR)$(PREFIX)/share/man/man1
THEMEDIR = $(DESTDIR)$(PREFIX)/share/elma/themes

.PHONY: build install

build:
	$(CARGO) build --release --locked --bin elma

# Does not build anything, as root often has no Rust toolchain, and would leave
# files in the target folder that only root can change.
install:
	@test -f "$(CARGO_TARGET_DIR)/release/elma" || { echo "Run 'make' first." >&2; exit 1; }
	install -d "$(BINDIR)" "$(MANDIR)" "$(THEMEDIR)"
	install -m 755 "$(CARGO_TARGET_DIR)/release/elma" "$(BINDIR)"
	install -m 644 docs/elma.1 "$(MANDIR)"
	install -m 644 themes/*.toml "$(THEMEDIR)"
