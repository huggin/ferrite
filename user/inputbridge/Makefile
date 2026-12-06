# inputbridge: see inputbridge.c. Needs wayland (client + wayland-scanner) and libxkbcommon.
PROTOS = wlr-virtual-pointer-unstable-v1 virtual-keyboard-unstable-v1
GEN = $(PROTOS:%=gen/%-client-protocol.h) $(PROTOS:%=gen/%-protocol.c)
CFLAGS ?= -O2 -Wall -Wextra -Werror

inputbridge: inputbridge.c $(GEN)
	$(CC) $(CFLAGS) -Igen -o $@ inputbridge.c $(PROTOS:%=gen/%-protocol.c) $$(pkg-config --cflags --libs wayland-client xkbcommon)

gen/%-client-protocol.h: protocol/%.xml
	@mkdir -p gen; wayland-scanner client-header $< $@
gen/%-protocol.c: protocol/%.xml
	@mkdir -p gen; wayland-scanner private-code $< $@

clean:
	rm -f inputbridge $(GEN)
