// SPDX-License-Identifier: MIT
/* Native 10-bit PQ/BT.2020 DMA-BUF client. No client-side GPU compute. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#include <linux/dma-buf.h>
#include <xf86drm.h>
#include <drm_fourcc.h>
#include <drm_mode.h>
#include <wayland-client.h>
#include "xdg-shell-client-protocol.h"
#include "linux-dmabuf-client-protocol.h"
#include "color-management-client-protocol.h"

#define W 512
#define H 320
#define FRAMES 180
static struct wl_display *display;
static struct wl_compositor *compositor;
static struct xdg_wm_base *wm;
static struct zwp_linux_dmabuf_v1 *dmabuf;
static struct wp_color_manager_v1 *manager;
static struct wl_surface *surface;
static int configured, color_ready, can_draw = 1, closed;
static unsigned frames;
static uint64_t start_ns, last_ns;
struct image { struct wl_buffer *buffer; uint32_t *pixels; uint32_t pitch; size_t size; int fd, busy; };
static struct image images[3];
static void draw(void);

static void fail(const char *s) { perror(s); exit(1); }
static uint64_t now(void) {
    struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}
static void released(void *data, struct wl_buffer *buffer) {
    (void)buffer; ((struct image *)data)->busy = 0; draw();
}
static const struct wl_buffer_listener buffer_listener = { released };
static void frame_done(void *data, struct wl_callback *cb, uint32_t ms) {
    (void)data; (void)ms; wl_callback_destroy(cb);
    last_ns = now(); can_draw = 1; draw();
}
static const struct wl_callback_listener frame_listener = { frame_done };

static double pq(double nits) {
    double p = pow(nits / 10000.0, 2610.0 / 16384.0);
    return pow((3424.0 / 4096.0 + 2413.0 / 128.0 * p) /
               (1.0 + 2392.0 / 128.0 * p), 2523.0 / 32.0);
}
static void draw(void) {
    if (!configured || !color_ready || !can_draw || frames >= FRAMES) return;
    struct image *im = NULL;
    for (unsigned i = 0; i < 3; i++) if (!images[i].busy) { im = &images[i]; break; }
    if (!im) return;
    struct dma_buf_sync sync = { .flags = DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE };
    if (ioctl(im->fd, DMA_BUF_IOCTL_SYNC, &sync)) fail("sync start");
    memset(im->pixels, 0, im->size);
    const double levels[] = { 10, 50, 100, 203, 400, 800, 1000 };
    for (unsigned y = 50; y < 160; y++) for (unsigned x = 40; x < W - 40; x++) {
        unsigned v = lround(pq(levels[((x - 40 + frames) / 55) % 7]) * 1023);
        im->pixels[y * (im->pitch / 4) + x] = (3U << 30) | v | (v << 10) | (v << 20);
    }
    sync.flags = DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE;
    if (ioctl(im->fd, DMA_BUF_IOCTL_SYNC, &sync)) fail("sync end");
    im->busy = 1; can_draw = 0;
    wl_surface_attach(surface, im->buffer, 0, 0);
    wl_surface_damage_buffer(surface, 0, 0, W, H);
    struct wl_callback *cb = wl_surface_frame(surface);
    wl_callback_add_listener(cb, &frame_listener, NULL);
    if (!frames) start_ns = now();
    wl_surface_commit(surface); frames++;
}
static void configure(void *data, struct xdg_surface *xdg, uint32_t serial) {
    (void)data; xdg_surface_ack_configure(xdg, serial); configured = 1; draw();
}
static const struct xdg_surface_listener xdg_listener = { configure };
static void top_configure(void *data, struct xdg_toplevel *top, int32_t w, int32_t h, struct wl_array *states) {
    (void)data; (void)top; (void)w; (void)h; (void)states;
}
static void top_close(void *data, struct xdg_toplevel *top) { (void)data; (void)top; closed = 1; }
static const struct xdg_toplevel_listener top_listener = { .configure = top_configure, .close = top_close };
static void ping(void *data, struct xdg_wm_base *base, uint32_t serial) { (void)data; xdg_wm_base_pong(base, serial); }
static const struct xdg_wm_base_listener wm_listener = { ping };
static void desc_failed(void *data, struct wp_image_description_v1 *desc, uint32_t cause, const char *msg) {
    (void)data; (void)desc; fprintf(stderr, "HDR description failed %u: %s\n", cause, msg); exit(2);
}
static void desc_ready(void *data, struct wp_image_description_v1 *desc, uint32_t id) {
    struct wp_color_management_surface_v1 *cs = data;
    printf("HDR_DESCRIPTION_READY id=%u primaries=BT2020 transfer=PQ buffer=AR30\n", id);
    wp_color_management_surface_v1_set_image_description(cs, desc, WP_COLOR_MANAGER_V1_RENDER_INTENT_PERCEPTUAL);
    color_ready = 1; draw();
}
static const struct wp_image_description_v1_listener desc_listener = { .failed = desc_failed, .ready = desc_ready };
static void manager_value(void *data, struct wp_color_manager_v1 *m, uint32_t value) { (void)data; (void)m; (void)value; }
static void manager_done(void *data, struct wp_color_manager_v1 *m) { (void)data; (void)m; }
static const struct wp_color_manager_v1_listener manager_listener = {
    manager_value, manager_value, manager_value, manager_value, manager_done,
};
static void global(void *data, struct wl_registry *registry, uint32_t name, const char *interface, uint32_t version) {
    (void)data;
    if (!strcmp(interface, "wl_compositor") && version >= 4)
        compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 4);
    else if (!strcmp(interface, "xdg_wm_base")) {
        wm = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
        xdg_wm_base_add_listener(wm, &wm_listener, NULL);
    } else if (!strcmp(interface, "zwp_linux_dmabuf_v1") && version >= 3)
        dmabuf = wl_registry_bind(registry, name, &zwp_linux_dmabuf_v1_interface, 3);
    else if (!strcmp(interface, "wp_color_manager_v1")) {
        manager = wl_registry_bind(registry, name, &wp_color_manager_v1_interface, 1);
        wp_color_manager_v1_add_listener(manager, &manager_listener, NULL);
    }
}
static void removed(void *data, struct wl_registry *registry, uint32_t name) { (void)data; (void)registry; (void)name; }
static const struct wl_registry_listener registry_listener = { global, removed };

int main(void) {
    setbuf(stdout, NULL);
    display = wl_display_connect(NULL); if (!display) fail("wayland connect");
    struct wl_registry *registry = wl_display_get_registry(display);
    wl_registry_add_listener(registry, &registry_listener, NULL);
    if (wl_display_roundtrip(display) < 0 || wl_display_roundtrip(display) < 0) fail("registry");
    if (!compositor || !wm || !dmabuf || !manager) { fprintf(stderr,"missing HDR/DMA-BUF protocols\n"); return 2; }
    int drmfd = drmOpen("apple", NULL); if (drmfd < 0) fail("DCP allocation fd");
    for (unsigned i = 0; i < 3; i++) {
        struct image *im = &images[i];
        struct drm_mode_create_dumb create = { .width = W, .height = H, .bpp = 32 };
        if (ioctl(drmfd, DRM_IOCTL_MODE_CREATE_DUMB, &create)) fail("create dumb");
        struct drm_mode_map_dumb map = { .handle = create.handle };
        if (ioctl(drmfd, DRM_IOCTL_MODE_MAP_DUMB, &map)) fail("map dumb");
        im->pixels = mmap(NULL, create.size, PROT_READ | PROT_WRITE, MAP_SHARED, drmfd, map.offset);
        if (im->pixels == MAP_FAILED) fail("mmap");
        im->size = create.size; im->pitch = create.pitch;
        if (drmPrimeHandleToFD(drmfd, create.handle, DRM_CLOEXEC | DRM_RDWR, &im->fd)) fail("export");
        struct zwp_linux_buffer_params_v1 *params = zwp_linux_dmabuf_v1_create_params(dmabuf);
        zwp_linux_buffer_params_v1_add(params, im->fd, 0, 0, im->pitch, 0, 0);
        im->buffer = zwp_linux_buffer_params_v1_create_immed(params, W, H, DRM_FORMAT_ARGB2101010, 0);
        zwp_linux_buffer_params_v1_destroy(params);
        wl_buffer_add_listener(im->buffer, &buffer_listener, im);
        struct drm_mode_destroy_dumb destroy = { .handle = create.handle };
        ioctl(drmfd, DRM_IOCTL_MODE_DESTROY_DUMB, &destroy);
    }
    surface = wl_compositor_create_surface(compositor);
    struct wp_color_management_surface_v1 *cs = wp_color_manager_v1_get_surface(manager, surface);
    struct wp_image_description_creator_params_v1 *params = wp_color_manager_v1_create_parametric_creator(manager);
    wp_image_description_creator_params_v1_set_tf_named(params, WP_COLOR_MANAGER_V1_TRANSFER_FUNCTION_ST2084_PQ);
    wp_image_description_creator_params_v1_set_primaries_named(params, WP_COLOR_MANAGER_V1_PRIMARIES_BT2020);
    struct wp_image_description_v1 *desc = wp_image_description_creator_params_v1_create(params);
    wp_image_description_v1_add_listener(desc, &desc_listener, cs);
    struct xdg_surface *xdg = xdg_wm_base_get_xdg_surface(wm, surface);
    xdg_surface_add_listener(xdg, &xdg_listener, NULL);
    struct xdg_toplevel *top = xdg_surface_get_toplevel(xdg);
    xdg_toplevel_add_listener(top, &top_listener, NULL);
    xdg_toplevel_set_title(top, "Native 10-bit BT.2020 / PQ DMA-BUF");
    wl_surface_commit(surface);
    while (!closed && !(frames == FRAMES && can_draw))
        if (wl_display_dispatch(display) < 0) fail("Wayland dispatch");
    if (frames != FRAMES) { fprintf(stderr,"closed early at %u frames\n",frames); return 2; }
    printf("HDR_CLIENT_PASS frames=%u frame_callbacks_seconds=%.6f callback_fps=%.3f\n", frames,
           (last_ns-start_ns)/1e9, frames*1e9/(last_ns-start_ns));
    xdg_toplevel_destroy(top); xdg_surface_destroy(xdg);
    wp_color_management_surface_v1_destroy(cs);
    wp_image_description_v1_destroy(desc); wl_surface_destroy(surface);
    for (unsigned i = 0; i < 3; i++) {
        wl_buffer_destroy(images[i].buffer); munmap(images[i].pixels, images[i].size); close(images[i].fd);
    }
    wl_display_flush(display); close(drmfd); wl_display_disconnect(display); return 0;
}
