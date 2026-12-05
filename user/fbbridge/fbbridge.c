// fbbridge: run a wlroots compositor (Sway) on a plain framebuffer.
//
// ferrite has no DRM/KMS and no udev. Sway runs with its headless backend and
// the pixman (CPU) renderer; fbbridge, started by Sway, is an ordinary client:
//  - screen: wlr-screencopy copy_with_damage of the output into shared memory,
//    then only the damaged rectangle is copied to /dev/fb0
//  - input: every /dev/input/event* keyboard and mouse is grabbed (EVIOCGRAB, so
//    keystrokes stop reaching the text console) and replayed into Sway through
//    zwp_virtual_keyboard_v1 and zwlr_virtual_pointer_v1
//  - the console is put in KD_GRAPHICS while it runs and back in KD_TEXT on exit
//
// Usage: fbbridge          (from the compositor: exec fbbridge)
//        fbbridge --size   print the framebuffer's WIDTHxHEIGHT and exit
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/fb.h>
#include <linux/input.h>
#include <linux/kd.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>
#include <xkbcommon/xkbcommon.h>
#include "virtual-keyboard-unstable-v1-client-protocol.h"
#include "wlr-screencopy-unstable-v1-client-protocol.h"
#include "wlr-virtual-pointer-unstable-v1-client-protocol.h"

#define MAX_INPUTS 16
#define BIT(a, n) ((a)[(n) / 8] & (1 << ((n) % 8)))

static void die(const char *what) { fprintf(stderr, "fbbridge: %s: %s\n", what, strerror(errno)); exit(1); }

// ---- framebuffer
static struct { uint8_t *mem; uint32_t w, h, stride; int swap_rb; } fb;

static void fb_open(void) {
	int fd = open("/dev/fb0", O_RDWR | O_CLOEXEC);
	if (fd < 0) die("/dev/fb0");
	struct fb_var_screeninfo v;
	struct fb_fix_screeninfo f;
	if (ioctl(fd, FBIOGET_VSCREENINFO, &v) || ioctl(fd, FBIOGET_FSCREENINFO, &f)) die("fb0 screeninfo");
	if (v.bits_per_pixel != 32) { fprintf(stderr, "fbbridge: %u bpp framebuffer, need 32\n", v.bits_per_pixel); exit(1); }
	fb.w = v.xres, fb.h = v.yres, fb.stride = f.line_length;
	fb.swap_rb = v.red.offset == 0; // RGBX framebuffer, Wayland XRGB8888 is BGRX in memory
	fb.mem = mmap(NULL, (size_t)fb.stride * fb.h, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	if (fb.mem == MAP_FAILED) die("mmap /dev/fb0");
	close(fd);
}

// ---- console text/graphics mode
static int console_fd = -1;
static void console_text(void) { if (console_fd >= 0) ioctl(console_fd, KDSETMODE, KD_TEXT); }
static void on_signal(int sig) { (void)sig; console_text(); _exit(0); }

// ---- Wayland globals
static struct wl_display *display;
static struct wl_shm *shm;
static struct wl_seat *seat;
static struct wl_output *output;
static struct zwlr_screencopy_manager_v1 *screencopy;
static struct zwlr_virtual_pointer_manager_v1 *pointer_mgr;
static struct zwp_virtual_keyboard_manager_v1 *keyboard_mgr;

static void global(void *data, struct wl_registry *r, uint32_t name, const char *iface, uint32_t version) {
	(void)data;
	if (!strcmp(iface, wl_shm_interface.name)) shm = wl_registry_bind(r, name, &wl_shm_interface, 1);
	else if (!strcmp(iface, wl_seat_interface.name) && !seat) seat = wl_registry_bind(r, name, &wl_seat_interface, 1);
	else if (!strcmp(iface, wl_output_interface.name) && !output) output = wl_registry_bind(r, name, &wl_output_interface, 1);
	else if (!strcmp(iface, zwlr_screencopy_manager_v1_interface.name))
		screencopy = wl_registry_bind(r, name, &zwlr_screencopy_manager_v1_interface, version < 2 ? version : 2);
	else if (!strcmp(iface, zwlr_virtual_pointer_manager_v1_interface.name))
		pointer_mgr = wl_registry_bind(r, name, &zwlr_virtual_pointer_manager_v1_interface, 1);
	else if (!strcmp(iface, zwp_virtual_keyboard_manager_v1_interface.name))
		keyboard_mgr = wl_registry_bind(r, name, &zwp_virtual_keyboard_manager_v1_interface, 1);
}
static void global_remove(void *data, struct wl_registry *r, uint32_t name) { (void)data, (void)r, (void)name; }
static const struct wl_registry_listener registry_listener = { global, global_remove };

// ---- screen: one shm buffer, refilled with each damaged frame
static struct { struct wl_buffer *buf; uint8_t *data; uint32_t w, h, stride, format; size_t size; } shot;
static struct { int32_t x0, y0, x1, y1; } dmg;

static void shot_alloc(uint32_t format, uint32_t w, uint32_t h, uint32_t stride) {
	if (shot.buf && shot.w == w && shot.h == h && shot.stride == stride && shot.format == format) return;
	if (shot.buf) { wl_buffer_destroy(shot.buf); munmap(shot.data, shot.size); }
	shot.w = w, shot.h = h, shot.stride = stride, shot.format = format, shot.size = (size_t)stride * h;
	int fd = memfd_create("fbbridge", MFD_CLOEXEC);
	if (fd < 0 || ftruncate(fd, shot.size)) die("memfd");
	shot.data = mmap(NULL, shot.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	if (shot.data == MAP_FAILED) die("mmap shm");
	struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, shot.size);
	shot.buf = wl_shm_pool_create_buffer(pool, 0, w, h, stride, format);
	wl_shm_pool_destroy(pool);
	close(fd);
}

static void capture(void);

static void frame_buffer(void *data, struct zwlr_screencopy_frame_v1 *f, uint32_t format, uint32_t w, uint32_t h, uint32_t stride) {
	(void)data;
	if (format != WL_SHM_FORMAT_XRGB8888 && format != WL_SHM_FORMAT_ARGB8888) {
		fprintf(stderr, "fbbridge: compositor offers shm format %#x, need XRGB8888\n", format);
		exit(1);
	}
	shot_alloc(format, w, h, stride);
	dmg.x0 = dmg.y0 = INT32_MAX, dmg.x1 = dmg.y1 = 0;
	zwlr_screencopy_frame_v1_copy_with_damage(f, shot.buf);
}
static void frame_flags(void *data, struct zwlr_screencopy_frame_v1 *f, uint32_t flags) { (void)data, (void)f, (void)flags; }
static void frame_damage(void *data, struct zwlr_screencopy_frame_v1 *f, uint32_t x, uint32_t y, uint32_t w, uint32_t h) {
	(void)data, (void)f;
	if ((int32_t)x < dmg.x0) dmg.x0 = x;
	if ((int32_t)y < dmg.y0) dmg.y0 = y;
	if ((int32_t)(x + w) > dmg.x1) dmg.x1 = x + w;
	if ((int32_t)(y + h) > dmg.y1) dmg.y1 = y + h;
}
static void frame_ready(void *data, struct zwlr_screencopy_frame_v1 *f, uint32_t sec_hi, uint32_t sec_lo, uint32_t nsec) {
	(void)data, (void)sec_hi, (void)sec_lo, (void)nsec;
	int32_t x1 = dmg.x1 < (int32_t)fb.w ? dmg.x1 : (int32_t)fb.w, y1 = dmg.y1 < (int32_t)fb.h ? dmg.y1 : (int32_t)fb.h;
	if (x1 > (int32_t)shot.w) x1 = shot.w;
	if (y1 > (int32_t)shot.h) y1 = shot.h;
	for (int32_t y = dmg.y0; y < y1; y++) {
		const uint32_t *src = (const uint32_t *)(shot.data + (size_t)y * shot.stride) + dmg.x0;
		uint32_t *dst = (uint32_t *)(fb.mem + (size_t)y * fb.stride) + dmg.x0;
		if (!fb.swap_rb) { memcpy(dst, src, (size_t)(x1 - dmg.x0) * 4); continue; }
		for (int32_t x = 0; x < x1 - dmg.x0; x++) {
			uint32_t p = src[x];
			dst[x] = (p & 0xff00ff00) | (p & 0xff) << 16 | (p >> 16 & 0xff);
		}
	}
	zwlr_screencopy_frame_v1_destroy(f);
	capture();
}
static void frame_failed(void *data, struct zwlr_screencopy_frame_v1 *f) {
	(void)data;
	zwlr_screencopy_frame_v1_destroy(f);
	capture();
}
static const struct zwlr_screencopy_frame_v1_listener frame_listener = {
	.buffer = frame_buffer, .flags = frame_flags, .ready = frame_ready, .failed = frame_failed, .damage = frame_damage,
};

// copy_with_damage waits for the next change, so an idle screen costs nothing
static void capture(void) {
	struct zwlr_screencopy_frame_v1 *f = zwlr_screencopy_manager_v1_capture_output(screencopy, 1, output);
	zwlr_screencopy_frame_v1_add_listener(f, &frame_listener, NULL);
}

// ---- input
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
		if (ioctl(fd, EVIOCGRAB, 1)) fprintf(stderr, "fbbridge: %s: grab: %s\n", path, strerror(errno));
		inputs[n_inputs].fd = fd, inputs[n_inputs++].keyboard = keyboard;
	}
}

static void setup_keyboard(void) {
	struct xkb_context *ctx = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
	struct xkb_keymap *km = ctx ? xkb_keymap_new_from_names(ctx, NULL, XKB_KEYMAP_COMPILE_NO_FLAGS) : NULL; // XKB_DEFAULT_* env
	if (!km) { fprintf(stderr, "fbbridge: no xkb keymap\n"); exit(1); }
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

int main(int argc, char **argv) {
	fb_open();
	if (argc > 1 && !strcmp(argv[1], "--size")) { printf("%ux%u\n", fb.w, fb.h); return 0; }
	if (!(display = wl_display_connect(NULL))) { fprintf(stderr, "fbbridge: no Wayland display (run it from the compositor)\n"); return 1; }
	struct wl_registry *reg = wl_display_get_registry(display);
	wl_registry_add_listener(reg, &registry_listener, NULL);
	wl_display_roundtrip(display);
	if (!shm || !seat || !output || !screencopy || !pointer_mgr || !keyboard_mgr) {
		fprintf(stderr, "fbbridge: compositor lacks wl_shm, a seat, an output, wlr-screencopy, wlr-virtual-pointer or virtual-keyboard\n");
		return 1;
	}
	console_fd = open("/dev/tty0", O_RDWR | O_CLOEXEC);
	if (console_fd < 0) console_fd = open("/dev/console", O_RDWR | O_CLOEXEC);
	ioctl(console_fd, KDSETMODE, KD_GRAPHICS);
	signal(SIGTERM, on_signal), signal(SIGINT, on_signal), signal(SIGHUP, on_signal);
	atexit(console_text);

	setup_keyboard();
	vptr = zwlr_virtual_pointer_manager_v1_create_virtual_pointer(pointer_mgr, seat);
	open_inputs();
	fprintf(stderr, "fbbridge: %ux%u framebuffer, %d input device(s)\n", fb.w, fb.h, n_inputs);
	capture();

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
