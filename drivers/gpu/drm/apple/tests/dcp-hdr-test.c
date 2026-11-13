// SPDX-License-Identifier: GPL-2.0-only OR MIT
/* Standalone real KMS HDR scanout and atomic-validation probe. */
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
#include <unistd.h>
#include <xf86drm.h>
#include <xf86drmMode.h>
#include <drm_fourcc.h>
#include <drm_mode.h>

static int fd;
static uint32_t connector, crtc, plane, mode_blob, pq_blob, fb, sdr_fb, fp16_fb;
static unsigned width, height;

static uint32_t property(uint32_t object, uint32_t type, const char *name)
{
    drmModeObjectProperties *props = drmModeObjectGetProperties(fd, object, type);
    if (!props) { perror("properties"); exit(1); }
    for (unsigned i = 0; i < props->count_props; i++) {
        drmModePropertyRes *p = drmModeGetProperty(fd, props->props[i]);
        int matches = !strcmp(p->name, name);
        uint32_t id = p->prop_id;
        drmModeFreeProperty(p);
        if (matches) { drmModeFreeObjectProperties(props); return id; }
    }
    fprintf(stderr, "missing property %u:%s\n", object, name); exit(1);
}

static void add(drmModeAtomicReq *req, uint32_t object, uint32_t type,
                const char *name, uint64_t value)
{
    if (drmModeAtomicAddProperty(req, object, property(object, type, name), value) < 0) {
        perror(name); exit(1);
    }
}

static int commit(uint32_t buffer, uint32_t metadata, unsigned colorspace,
                  int test_only, int active)
{
    drmModeAtomicReq *req = drmModeAtomicAlloc();
    add(req, connector, DRM_MODE_OBJECT_CONNECTOR, "CRTC_ID", active ? crtc : 0);
    add(req, connector, DRM_MODE_OBJECT_CONNECTOR, "HDR_OUTPUT_METADATA", metadata);
    add(req, connector, DRM_MODE_OBJECT_CONNECTOR, "Colorspace", colorspace);
    add(req, crtc, DRM_MODE_OBJECT_CRTC, "ACTIVE", active);
    add(req, crtc, DRM_MODE_OBJECT_CRTC, "MODE_ID", active ? mode_blob : 0);
    add(req, plane, DRM_MODE_OBJECT_PLANE, "FB_ID", active ? buffer : 0);
    add(req, plane, DRM_MODE_OBJECT_PLANE, "CRTC_ID", active ? crtc : 0);
    if (active) {
        add(req, plane, DRM_MODE_OBJECT_PLANE, "CRTC_X", 0);
        add(req, plane, DRM_MODE_OBJECT_PLANE, "CRTC_Y", 0);
        add(req, plane, DRM_MODE_OBJECT_PLANE, "CRTC_W", width);
        add(req, plane, DRM_MODE_OBJECT_PLANE, "CRTC_H", height);
        add(req, plane, DRM_MODE_OBJECT_PLANE, "SRC_X", 0);
        add(req, plane, DRM_MODE_OBJECT_PLANE, "SRC_Y", 0);
        add(req, plane, DRM_MODE_OBJECT_PLANE, "SRC_W", (uint64_t)width << 16);
        add(req, plane, DRM_MODE_OBJECT_PLANE, "SRC_H", (uint64_t)height << 16);
    }
    errno = 0;
    int r = drmModeAtomicCommit(fd, req, DRM_MODE_ATOMIC_ALLOW_MODESET |
                               (test_only ? DRM_MODE_ATOMIC_TEST_ONLY : 0), NULL);
    int error = errno;
    drmModeAtomicFree(req);
    return r ? -error : 0;
}

static int partial(uint32_t metadata, unsigned colorspace, int flip_only)
{
    drmModeAtomicReq *req = drmModeAtomicAlloc();
    if (flip_only) add(req, plane, DRM_MODE_OBJECT_PLANE, "FB_ID", fb);
    else {
        add(req, connector, DRM_MODE_OBJECT_CONNECTOR, "HDR_OUTPUT_METADATA", metadata);
        add(req, connector, DRM_MODE_OBJECT_CONNECTOR, "Colorspace", colorspace);
    }
    errno = 0;
    int result = drmModeAtomicCommit(fd, req, 0, NULL), error = errno;
    drmModeAtomicFree(req);
    return result ? -error : 0;
}

static double pq(double nits)
{
    double p = pow(nits / 10000.0, 2610.0 / 16384.0);
    return pow((3424.0 / 4096.0 + 2413.0 / 128.0 * p) /
               (1.0 + 2392.0 / 128.0 * p), 2523.0 / 32.0);
}

static uint32_t make_fb(uint32_t format)
{
    int half = format == DRM_FORMAT_ABGR16161616F;
    struct drm_mode_create_dumb create = {.width = width, .height = height, .bpp = half ? 64 : 32};
    if (ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &create)) { perror("dumb"); exit(1); }
    struct drm_mode_map_dumb map = {.handle = create.handle};
    if (ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &map)) { perror("map"); exit(1); }
    uint32_t *pixels = mmap(NULL, create.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, map.offset);
    if (pixels == MAP_FAILED) { perror("mmap"); exit(1); }
    memset(pixels, 0, create.size);
    /* Small highlights, dark background: no full-screen high-nit test. */
    const double levels[] = {10, 50, 100, 203, 400, 800, 1000};
    for (unsigned y = 60; y < 260 && y < height; y++)
        for (unsigned x = 60; x < 760 && x < width; x++) {
            unsigned bar = (x - 60) / 100;
            if (half) {
                _Float16 *p = (_Float16 *)((char *)pixels + y * create.pitch + x * 8);
                p[0] = p[1] = p[2] = (_Float16)pq(levels[bar]);
                p[3] = 1.0;
                continue;
            }
            unsigned v = lround(pq(levels[bar]) * 1023);
            pixels[y * (create.pitch / 4) + x] = format == DRM_FORMAT_ARGB2101010 ?
                (3U << 30) | (v << 20) | (v << 10) | v : 0xff202020;
        }
    munmap(pixels, create.size);
    uint32_t handles[4] = {create.handle}, pitches[4] = {create.pitch}, offsets[4] = {0}, id;
    if (drmModeAddFB2(fd, width, height, format, handles, pitches, offsets, &id, 0)) {
        perror("addfb2"); exit(1);
    }
    struct drm_mode_destroy_dumb destroy = {.handle = create.handle};
    ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &destroy);
    return id;
}

static void expect(const char *name, int result, int wanted)
{
    printf("HDR_TEST %s result=%d expected=%d\n", name, result, wanted);
    if (result != wanted) exit(2);
}

int main(int argc, char **argv)
{
    int test_only = argc == 2 && !strcmp(argv[1], "--test-only");
    if (argc > 1 && !test_only) return 2;
    setbuf(stdout, NULL);
    fd = drmOpen("apple", NULL);
    if (fd < 0) { perror("open apple"); return 1; }
    if (drmSetClientCap(fd, DRM_CLIENT_CAP_UNIVERSAL_PLANES, 1) ||
        drmSetClientCap(fd, DRM_CLIENT_CAP_ATOMIC, 1)) return 1;
    drmModeRes *res = drmModeGetResources(fd);
    drmModeConnector *conn = NULL;
    for (int i = 0; i < res->count_connectors; i++) {
        conn = drmModeGetConnector(fd, res->connectors[i]);
        if (conn->connection == DRM_MODE_CONNECTED && conn->connector_type == DRM_MODE_CONNECTOR_eDP)
            break;
        drmModeFreeConnector(conn); conn = NULL;
    }
    if (!conn || !conn->count_modes) { fprintf(stderr, "no internal display\n"); return 1; }
    connector = conn->connector_id;
    drmModeEncoder *encoder = drmModeGetEncoder(fd, conn->encoder_id);
    crtc = encoder && encoder->crtc_id ? encoder->crtc_id : res->crtcs[0];
    drmModeCrtc *old = drmModeGetCrtc(fd, crtc);
    drmModeModeInfo mode = old->mode_valid ? old->mode : conn->modes[0];
    width = mode.hdisplay; height = mode.vdisplay;
    if (drmModeCreatePropertyBlob(fd, &mode, sizeof(mode), &mode_blob)) return 1;
    drmModePlaneRes *planes = drmModeGetPlaneResources(fd);
    unsigned crtc_index = 0;
    while (res->crtcs[crtc_index] != crtc) crtc_index++;
    for (unsigned i = 0; i < planes->count_planes; i++) {
        drmModePlane *p = drmModeGetPlane(fd, planes->planes[i]);
        if (p->possible_crtcs & (1U << crtc_index)) {
            drmModeObjectProperties *props = drmModeObjectGetProperties(fd, p->plane_id, DRM_MODE_OBJECT_PLANE);
            uint32_t type_id = property(p->plane_id, DRM_MODE_OBJECT_PLANE, "type");
            for (unsigned n = 0; n < props->count_props; n++)
                if (props->props[n] == type_id && props->prop_values[n] == DRM_PLANE_TYPE_PRIMARY)
                    plane = p->plane_id;
            drmModeFreeObjectProperties(props);
        }
        drmModeFreePlane(p);
    }
    if (!plane) return 1;
    fb = make_fb(DRM_FORMAT_ARGB2101010); sdr_fb = make_fb(DRM_FORMAT_XRGB8888);
    fp16_fb = make_fb(DRM_FORMAT_ABGR16161616F);
    struct hdr_output_metadata hdr = {.metadata_type = 0};
    hdr.hdmi_metadata_type1.eotf = 2;
    hdr.hdmi_metadata_type1.metadata_type = 0;
    hdr.hdmi_metadata_type1.max_display_mastering_luminance = 1000;
    hdr.hdmi_metadata_type1.max_cll = 1000;
    hdr.hdmi_metadata_type1.max_fall = 400;
    if (drmModeCreatePropertyBlob(fd, &hdr, sizeof(hdr), &pq_blob)) return 1;
    /* DRM enum BT2020_RGB is 9; look it up so the test checks advertised enums. */
    uint32_t cp = property(connector, DRM_MODE_OBJECT_CONNECTOR, "Colorspace");
    drmModePropertyRes *color = drmModeGetProperty(fd, cp);
    unsigned bt2020 = 0;
    for (int i = 0; i < color->count_enums; i++)
        if (!strcmp(color->enums[i].name, "BT2020_RGB")) bt2020 = color->enums[i].value;
    if (!bt2020) { fprintf(stderr, "missing BT2020_RGB enum\n"); return 1; }
    printf("HDR_SCANOUT connector=%u crtc=%u plane=%u %ux%u bt2020=%u\n",
           connector, crtc, plane, width, height, bt2020);
    expect("pq-test-only", commit(fb, pq_blob, bt2020, 1, 1), 0);
    expect("pq-requires-bt2020", commit(fb, pq_blob, 0, 1, 1), -EINVAL);
    expect("pq-eight-bit-transition-test", commit(sdr_fb, pq_blob, bt2020, 1, 1), 0);
    uint32_t bad_blob;
    drmModeCreatePropertyBlob(fd, &hdr, sizeof(hdr) - 1, &bad_blob);
    expect("reject-short-metadata", commit(fb, bad_blob, bt2020, 1, 1), -EINVAL);
    drmModeDestroyPropertyBlob(fd, bad_blob);
    hdr.hdmi_metadata_type1.eotf = 3;
    drmModeCreatePropertyBlob(fd, &hdr, sizeof(hdr), &bad_blob);
    expect("reject-unqualified-hlg", commit(fb, bad_blob, bt2020, 1, 1), -EINVAL);
    drmModeDestroyPropertyBlob(fd, bad_blob);
    if (test_only) { puts("HDR_TEST_ONLY_COMPLETE"); return 0; }
    expect("pq-real-commit", commit(fb, pq_blob, bt2020, 0, 1), 0);
    sleep(4);
    expect("pq-plane-only-flip", partial(0, 0, 1), 0);
    expect("metadata-only-sdr", partial(0, 0, 0), 0);
    expect("metadata-only-pq", partial(pq_blob, bt2020, 0), 0);
    sleep(2);
    expect("pq-fp16-test-only", commit(fp16_fb, pq_blob, bt2020, 1, 1), 0);
    expect("pq-fp16-real-commit", commit(fp16_fb, pq_blob, bt2020, 0, 1), 0);
    sleep(2);
    expect("sdr-restore", commit(sdr_fb, 0, 0, 0, 1), 0);
    sleep(2);
    expect("disable", commit(0, 0, 0, 0, 0), 0);
    puts("HDR_KMS_SEQUENCE_COMPLETE");
    return 0;
}
