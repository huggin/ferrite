# fbbridge: see fbbridge.c. Needs wayland (client + wayland-scanner) and libxkbcommon.
PROTOS = wlr-screencopy-unstable-v1 wlr-virtual-pointer-unstable-v1 virtual-keyboard-unstable-v1
GEN = $(PROTOS:%=gen/%-client-protocol.h) $(PROTOS:%=gen/%-protocol.c)
CFLAGS ?= -O2 -Wall -Wextra -Werror

fbbridge: fbbridge.c $(GEN)
	$(CC) $(CFLAGS) -Igen -o $@ fbbridge.c $(PROTOS:%=gen/%-protocol.c) $$(pkg-config --cflags --libs wayland-client xkbcommon)

gen/%-client-protocol.h: protocol/%.xml
	@mkdir -p gen; wayland-scanner client-header $< $@
gen/%-protocol.c: protocol/%.xml
	@mkdir -p gen; wayland-scanner private-code $< $@

clean:
	rm -f fbbridge $(GEN)
