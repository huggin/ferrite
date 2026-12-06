// inputbridge: USB keyboard and mouse for a wlroots compositor (Sway) on ferrite.
//
// ferrite has no udev, so libinput finds no devices. inputbridge, started by
// Sway, grabs every /dev/input/event* keyboard and mouse (EVIOCGRAB, so
// keystrokes stop reaching the text console) and replays them into Sway as an
// ordinary client through zwp_virtual_keyboard_v1 and zwlr_virtual_pointer_v1.
// The screen is Sway's own: its DRM backend drives /dev/dri/card0.
//
// Usage: inputbridge   (from the compositor: exec inputbridge)
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/input.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client.h>
#include <xkbcommon/xkbcommon.h>
#include "virtual-keyboard-unstable-v1-client-protocol.h"
#include "wlr-virtual-pointer-unstable-v1-client-protocol.h"

#define MAX_INPUTS 16
#define BIT(a, n) ((a)[(n) / 8] & (1 << ((n) % 8)))

static void die(const char *what) { fprintf(stderr, "inputbridge: %s: %s\n", what, strerror(errno)); exit(1); }

static struct wl_display *display;
static struct wl_seat *seat;
static struct zwlr_virtual_pointer_manager_v1 *pointer_mgr;
static struct zwp_virtual_keyboard_manager_v1 *keyboard_mgr;

static void global(void *data, struct wl_registry *r, uint32_t name, const char *iface, uint32_t version) {
	(void)data, (void)version;
	if (!strcmp(iface, wl_seat_interface.name) && !seat) seat = wl_registry_bind(r, name, &wl_seat_interface, 1);
	else if (!strcmp(iface, zwlr_virtual_pointer_manager_v1_interface.name))
		pointer_mgr = wl_registry_bind(r, name, &zwlr_virtual_pointer_manager_v1_interface, 1);
	else if (!strcmp(iface, zwp_virtual_keyboard_manager_v1_interface.name))
		keyboard_mgr = wl_registry_bind(r, name, &zwp_virtual_keyboard_manager_v1_interface, 1);
}
static void global_remove(void *data, struct wl_registry *r, uint32_t name) { (void)data, (void)r, (void)name; }
static const struct wl_registry_listener registry_listener = { global, global_remove };

static struct zwp_virtual_keyboard_v1 *vkbd;
static struct zwlr_virtual_pointer_v1 *vptr;
static struct xkb_state *xkb;
static struct { int fd, keyboard; int32_t dx, dy, wheel; } inputs[MAX_INPUTS];
static int n_inputs;

static void open_inputs(void) {
	for (int i = 0; i < 32 && n_inputs < MAX_INPUTS; i++) {
		char path[32];
		snprintf(path, sizeof path, "/dev/input/event%d", i);
		int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
		if (fd < 0) continue;
		uint8_t ev[EV_MAX / 8 + 1] = {0}, keys[KEY_MAX / 8 + 1] = {0}, rel[REL_MAX / 8 + 1] = {0};
		ioctl(fd, EVIOCGBIT(0, sizeof ev), ev);
		ioctl(fd, EVIOCGBIT(EV_KEY, sizeof keys), keys);
		ioctl(fd, EVIOCGBIT(EV_REL, sizeof rel), rel);
		int keyboard = BIT(ev, EV_KEY) && BIT(keys, KEY_A), mouse = BIT(ev, EV_REL) && BIT(rel, REL_X);
		if (!keyboard && !mouse) { close(fd); continue; }
		if (ioctl(fd, EVIOCGRAB, 1)) fprintf(stderr, "inputbridge: %s: grab: %s\n", path, strerror(errno));
		inputs[n_inputs].fd = fd, inputs[n_inputs++].keyboard = keyboard;
	}
}

static void setup_keyboard(void) {
	struct xkb_context *ctx = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
	struct xkb_keymap *km = ctx ? xkb_keymap_new_from_names(ctx, NULL, XKB_KEYMAP_COMPILE_NO_FLAGS) : NULL; // XKB_DEFAULT_* env
	if (!km) { fprintf(stderr, "inputbridge: no xkb keymap\n"); exit(1); }
	xkb = xkb_state_new(km);
	char *s = xkb_keymap_get_as_string(km, XKB_KEYMAP_FORMAT_TEXT_V1);
	size_t n = strlen(s) + 1;
	int fd = memfd_create("keymap", MFD_CLOEXEC);
	if (fd < 0 || write(fd, s, n) != (ssize_t)n) die("keymap memfd");
	vkbd = zwp_virtual_keyboard_manager_v1_create_virtual_keyboard(keyboard_mgr, seat);
	zwp_virtual_keyboard_v1_keymap(vkbd, WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1, fd, n);
	close(fd);
	free(s);
}

static uint32_t ms(const struct input_event *e) { return (uint32_t)(e->input_event_sec * 1000 + e->input_event_usec / 1000); }

static void on_event(int i, const struct input_event *e) {
	if (inputs[i].keyboard && e->type == EV_KEY && e->value != 2) { // repeats are the client's job
		zwp_virtual_keyboard_v1_key(vkbd, ms(e), e->code, e->value ? WL_KEYBOARD_KEY_STATE_PRESSED : WL_KEYBOARD_KEY_STATE_RELEASED);
		if (xkb_state_update_key(xkb, e->code + 8, e->value ? XKB_KEY_DOWN : XKB_KEY_UP))
			zwp_virtual_keyboard_v1_modifiers(vkbd, xkb_state_serialize_mods(xkb, XKB_STATE_MODS_DEPRESSED),
				xkb_state_serialize_mods(xkb, XKB_STATE_MODS_LATCHED), xkb_state_serialize_mods(xkb, XKB_STATE_MODS_LOCKED),
				xkb_state_serialize_layout(xkb, XKB_STATE_LAYOUT_EFFECTIVE));
		return;
	}
	if (inputs[i].keyboard) return;
	if (e->type == EV_REL) {
		if (e->code == REL_X) inputs[i].dx += e->value;
		else if (e->code == REL_Y) inputs[i].dy += e->value;
		else if (e->code == REL_WHEEL) inputs[i].wheel += e->value;
	} else if (e->type == EV_KEY && e->code >= BTN_MOUSE && e->code < BTN_JOYSTICK) {
		zwlr_virtual_pointer_v1_button(vptr, ms(e), e->code, e->value ? WL_POINTER_BUTTON_STATE_PRESSED : WL_POINTER_BUTTON_STATE_RELEASED);
		zwlr_virtual_pointer_v1_frame(vptr);
	} else if (e->type == EV_SYN && e->code == SYN_REPORT) {
		if (inputs[i].dx || inputs[i].dy)
			zwlr_virtual_pointer_v1_motion(vptr, ms(e), wl_fixed_from_int(inputs[i].dx), wl_fixed_from_int(inputs[i].dy));
		if (inputs[i].wheel) { // wheel up is negative on the Wayland vertical axis; 15 px per detent like libinput
			zwlr_virtual_pointer_v1_axis_source(vptr, WL_POINTER_AXIS_SOURCE_WHEEL);
			zwlr_virtual_pointer_v1_axis_discrete(vptr, ms(e), WL_POINTER_AXIS_VERTICAL_SCROLL, wl_fixed_from_int(-15 * inputs[i].wheel), -inputs[i].wheel);
		}
		if (inputs[i].dx || inputs[i].dy || inputs[i].wheel) zwlr_virtual_pointer_v1_frame(vptr);
		inputs[i].dx = inputs[i].dy = inputs[i].wheel = 0;
	}
}

int main(void) {
	if (!(display = wl_display_connect(NULL))) { fprintf(stderr, "inputbridge: no Wayland display (run it from the compositor)\n"); return 1; }
	struct wl_registry *reg = wl_display_get_registry(display);
	wl_registry_add_listener(reg, &registry_listener, NULL);
	wl_display_roundtrip(display);
	if (!seat || !pointer_mgr || !keyboard_mgr) {
		fprintf(stderr, "inputbridge: compositor lacks a seat, wlr-virtual-pointer or virtual-keyboard\n");
		return 1;
	}
	setup_keyboard();
	vptr = zwlr_virtual_pointer_manager_v1_create_virtual_pointer(pointer_mgr, seat);
	open_inputs();
	fprintf(stderr, "inputbridge: %d input device(s)\n", n_inputs);

	struct pollfd p[1 + MAX_INPUTS];
	p[0] = (struct pollfd){ .fd = wl_display_get_fd(display), .events = POLLIN };
	for (int i = 0; i < n_inputs; i++) p[1 + i] = (struct pollfd){ .fd = inputs[i].fd, .events = POLLIN };
	for (;;) {
		while (wl_display_prepare_read(display)) if (wl_display_dispatch_pending(display) < 0) return 0;
		wl_display_flush(display);
		if (poll(p, 1 + n_inputs, -1) < 0 && errno != EINTR) { wl_display_cancel_read(display); die("poll"); }
		if (p[0].revents & (POLLERR | POLLHUP)) { wl_display_cancel_read(display); return 0; } // compositor gone
		if (p[0].revents & POLLIN) { if (wl_display_read_events(display) < 0) return 0; }
		else wl_display_cancel_read(display);
		if (wl_display_dispatch_pending(display) < 0) return 0;
		for (int i = 0; i < n_inputs; i++) {
			if (!(p[1 + i].revents & POLLIN)) continue;
			struct input_event ev[64];
			ssize_t n;
			while ((n = read(inputs[i].fd, ev, sizeof ev)) > 0)
				for (size_t k = 0; k < (size_t)n / sizeof *ev; k++) on_event(i, &ev[k]);
		}
	}
}
