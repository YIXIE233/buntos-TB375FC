// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 buntOS contributors
/*
 * VA-API on top of the stateful V4L2 decoder of the MT6897 (mt6897-vdec).
 *
 * The decoder reads the stream itself, so a picture is just the bytes of its
 * slices, queued as one buffer. Frames come back as plain NV12 (P010 for a
 * stream with 10 bits) in capture buffers, in the order of display. A surface is whichever capture buffer its
 * picture arrived in, and it is handed to the application as a dma-buf: no
 * pixel is copied here.
 *
 * VA-API works in the order of decoding and wants every picture in the surface
 * the application named. Pictures are matched to frames by a number carried in
 * the timestamp of the buffers.
 *
 * VP9 has frames that are decoded and not shown, which an application may show
 * later without telling the driver (show_existing_frame). The decoder never
 * puts such a frame out by itself, so right after it the driver sends the
 * one-byte frame that shows it. That frame changes nothing in the state of a
 * VP9 decoder.
 *
 * H.264 and HEVC come without their parameter sets: they are written again from
 * what the application parsed (mt6897_ps.c). They ask the decoder for every
 * frame as soon as it is decoded. Should it hold one back all the same, the
 * wait for that frame ends with a drain. After a drain the decoder has no
 * reference pictures, so the stream can go on only with a picture that needs
 * none. Any other fails with an error, as does what mt6897_ps.c refuses, and it
 * is up to the application to go on in software.
 *
 * AV1 comes as bare tiles, and its headers are written again (mt6897_av1.c).
 * Every picture goes out as a shown one, so the frame of a hidden one is there
 * when the application shows it. VA-API does not tell which reference slot a
 * picture goes to. Where that matters, the picture waits here for the next one,
 * which shows it, or until somebody asks for its frame.
 *
 * Some applications (Chromium) ask for the dma-buf of a surface before anything
 * is decoded into it, and use the frame without waiting for it. Such a surface
 * owns its memory, a buffer object of the GPU, from then on. The decoder writes
 * the frame straight into it, or it is copied if the decoder lays its frames out
 * in another way. vaEndPicture() then comes back only when the frame is there.
 *
 * The decoder has one session, and a browser keeps the context of a video that
 * is paused. So a context that has been at rest for a moment gives its session to
 * the next one that asks. It keeps what it sent since the last key frame. For its
 * next picture it gets a session again the same way, and the decoder reads those
 * pictures once more, so the application notices nothing. If the other video still
 * plays then, the driver decodes in software (mt6897_soft.c) up to a key frame that
 * finds the decoder free. A video that starts while another one plays is refused:
 * the application has a better software decoder. Not so for HEVC, where Chromium
 * has none, and for a video that only changes its size: those begin in software here.
 *
 * After 10 s without a picture a context gives its session away also if nobody asks.
 * The decoder then has no power, and another program can use it.
 *
 * On the TB375FC a decoder that gets its power while the built-in screen is off can
 * reset the tablet (docs/tb375fc/video-decode.md 7.4). So no session begins then:
 * the application or the software decoder here does the work.
 *
 * MT6897_VA_DEBUG=1 writes messages, MT6897_VA_NODE names the video device,
 * MT6897_VA_REORDER the reorder depth in the parameter sets (0), and
 * MT6897_VA_COPY=1 copies every frame of a surface that owns its memory, and
 * MT6897_VA_REST the milliseconds after which a context is at rest (500).
 * MT6897_VA_IDLE does the same for the 10 s, and MT6897_VA_PANEL names a file that
 * holds "enabled" while the built-in screen is on.
 *
 * The structure follows vaapi-mtk-vcp of the MT6895-Mainline project (MIT),
 * which does the same for the sibling SoC and its own kernel driver.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <glob.h>
#include <poll.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <drm/drm_fourcc.h>
#include <drm/panthor_drm.h>
#include <linux/dma-buf.h>
#include <linux/videodev2.h>
#include <va/va.h>
#include <va/va_backend.h>
#include <va/va_drmcommon.h>

#include "mt6897_av1.h"
#include "mt6897_ps.h"
#include "mt6897_soft.h"

#define DECODER_NAME	"mt6897-vdec"
#define MAX_W		4096
#define MAX_H		2176
#define MIN_W		64
#define MIN_H		64

#define N_CONFIG	16
#define N_CONTEXT	16
#define N_SURFACE	512
#define N_BUFFER	1024
#define N_IMAGE		16
#define N_IMAGE_FORMAT	2
#define N_OUT		6	/* buffers for the stream */
#define N_CAP		32	/* buffers for frames, at most */
#define N_CAP_FIRST	4	/* more are made when pictures wait for one */
#define MAX_SLICES	8192	/* in a picture */

/*
 * How the decoder lays out its frames, measured: widths go up to a multiple of
 * this (H.264: 16, but the GPU takes only 64), heights to one of these.
 */
#define FRAME_STRIDE	64
#define FRAME_LINES	64
#define FRAME_LINES_H264	32

#define ID_CONFIG	0x01000000u
#define ID_CONTEXT	0x02000000u
#define ID_SURFACE	0x04000000u
#define ID_BUFFER	0x08000000u
#define ID_IMAGE	0x10000000u

#define HEADER_WAIT_MS	5000
#define SUBMIT_WAIT_MS	4000
#define EXPORT_WAIT_MS	2000
#define CLOSE_WAIT_MS	100
#define FENCE_WAIT_MS	1000
#define MAX_UNIT	(8u << 20)	/* the largest picture that the decoder takes */
#define IDLE_MS		10000	/* no picture for this long: the session goes away by itself */
#define REST_MS		500	/* no picture for this long: the session is free for others */
#define HISTORY_MAX	(64u << 20)	/* what a context keeps of its stream */
#define HISTORY_UNITS	400	/* to decode them again takes 1 to 3 s in 4K */
#define CHANGE_MS	1000	/* a context this soon after another one ended is the same video, in another size */
#define HOLD_MS		500	/* no news from the decoder for this long: it holds a frame back */

enum { S_EMPTY, S_PENDING, S_READY, S_FAILED };
enum { D_NO, D_SENT, D_DONE };
/* The last AV1 picture: in its slot, not sent yet, or sent without being kept */
enum { L_NONE, L_HELD, L_UNKEPT };

static const struct {
	VAProfile profile;
	uint32_t fourcc;
} codecs[] = {
	{ VAProfileVP9Profile0, V4L2_PIX_FMT_VP9 },
	{ VAProfileVP9Profile2, V4L2_PIX_FMT_VP9 },
	{ VAProfileH264ConstrainedBaseline, V4L2_PIX_FMT_H264 },
	{ VAProfileH264Main, V4L2_PIX_FMT_H264 },
	{ VAProfileH264High, V4L2_PIX_FMT_H264 },
	{ VAProfileHEVCMain, V4L2_PIX_FMT_HEVC },
	{ VAProfileHEVCMain10, V4L2_PIX_FMT_HEVC },
	{ VAProfileAV1Profile0, V4L2_PIX_FMT_AV1 },
};
#define N_CODEC	(int)(sizeof(codecs) / sizeof(codecs[0]))

struct config {
	bool used;
	VAProfile profile;
	uint64_t seq;
};

struct surface {
	bool used;
	int width, height;
	int state;
	int ctx;		/* the context that decodes into it, or -1 */
	unsigned int ctx_gen;
	uint32_t fourcc;	/* codec named by vaCreateContext() targets, or 0 */
	int cap;		/* its capture buffer in that context, or -1 */
	int fd;			/* the frame as a dma-buf, or -1 */
	uint64_t own;		/* the memory behind fd is the surface's: a number of its own, or 0 */
	bool touched;		/* the application has named it for a picture */
	bool queued;		/* the decoder has its memory */
	bool ten;		/* 10 bits: P010 and not NV12 */
	uint32_t stride, lines, size;	/* the stride is in bytes */
	uint64_t cookie;
	uint64_t av1_id;	/* the AV1 picture that names this surface as its reference, or 0 */
};

struct buffer {
	bool used;
	VABufferType type;
	unsigned int size, count;
	void *data;
};

struct image {
	bool used;
	VAImage va;
};

/* A slice of H.264 or HEVC, or a tile of AV1, in the bytes of the picture */
struct slice {
	size_t offset, len;
	unsigned int row, col;	/* of the tile */
	VASliceParameterBufferH264 h264;
};

/* What the decoder gets for a picture */
struct picture {
	const uint8_t *data;
	size_t len;
	bool start;		/* the stream can begin here */
	bool other;		/* it begins another sequence */
	bool shown;		/* a frame comes out for it */
	uint8_t again;		/* VP9: the frame that shows a hidden one, or 0 */
	bool hold;		/* AV1: do not send it yet */
	struct surface *s;	/* AV1: where the frame goes, if not into the target */
	const uint8_t *cra;	/* HEVC: a CRA picture with its parameter sets, or NULL */
	size_t cra_len;
	bool leading;		/* HEVC: see struct unit */
	VAStatus st;		/* if it cannot be used */
};

/* What went to the decoder since the last picture it can begin with */
struct unit {
	size_t offset, len;
	uint64_t cookie;
	bool leading;		/* HEVC: shown before the last CRA picture, and needs what came before that */
};

struct history {
	uint8_t *data;
	size_t len, cap;
	struct unit *units;
	int n;
	int point;		/* HEVC: 1 + the unit of a CRA picture that the stream can begin with later, or 0 */
	bool broken;		/* too much: the session cannot be given away until the next key frame */
};

struct context {
	bool used;
	unsigned int gen;
	int fd;
	VAProfile profile;
	uint32_t fourcc;
	int width, height;
	int nout;
	void *out_map[N_OUT];
	size_t out_len;
	bool out_busy[N_OUT];
	bool capturing;
	struct v4l2_format cap_fmt;
	int ncap, queued;
	int cap_fd[N_CAP];
	int first;		/* the surface of the first picture, before frames flow */
	bool import;		/* frames go straight into surfaces that own their memory... */
	uint64_t slot_own[N_CAP];	/* ...each through the same buffer number every time */
	uint64_t slot_used[N_CAP];
	bool slot_busy[N_CAP];
	bool ten;		/* the frames are P010 */
	uint32_t stride, lines, size;
	uint64_t seq;
	int target;		/* the surface of the picture being put together, or -1 */
	uint8_t *au;
	size_t au_len, au_cap;
	bool failed;
	uint64_t news;		/* when something last went to the decoder or came from it */
	uint64_t last_use;	/* when the application last had a picture decoded */
	bool parked;		/* another context has the session */
	bool replayed;		/* the session began with old pictures: frames are copied */
	struct soft *soft;	/* the decoder in place of a session, or NULL */
	struct history history;
	int drain;

	/* The picture being put together, and what the decoder was told (not VP9) */
	union {
		VAPictureParameterBufferH264 h264;
		VAPictureParameterBufferHEVC hevc;
		VADecPictureParameterBufferAV1 av1;
	} pic;
	union {
		VAIQMatrixBufferH264 h264;
		VAIQMatrixBufferHEVC hevc;
	} iq;
	bool have_pic, have_iq;
	struct slice *slices;
	int nslices, slices_cap, slices_filled;
	bool have_loose;	/* bytes that came before the parameters of their slices */
	size_t loose, loose_len;
	uint8_t *es;
	size_t es_cap;
	uint8_t sps[PS_MAX], pps[PS_MAX];
	size_t sps_len, pps_len;
	unsigned int l0_default, l1_default;

	struct av1_slot slots[AV1_SLOTS];
	struct av1_pic av1, last;
	int last_state;
	uint64_t last_cookie;	/* of the frame of a held picture */
	uint8_t *again;		/* the last picture once more, to go in front of the next one */
	size_t again_len, again_cap;
	unsigned int num_pics, num_held, num_again;
};

struct driver {
	pthread_mutex_t lock;
	VADriverContextP va;
	char node[32];
	unsigned int gen;
	uint64_t owns;
	uint64_t config_seq;
	uint64_t ended;		/* when a context that had decoded something went away */
	int panel;		/* tells whether the built-in screen is on, or -1 */
	pthread_t idle;		/* takes the session from a context without work */
	pthread_cond_t opened;
	bool idle_runs, stop;
	struct config configs[N_CONFIG];
	struct context contexts[N_CONTEXT];
	struct surface surfaces[N_SURFACE];
	struct buffer buffers[N_BUFFER];
	struct image images[N_IMAGE];
};

static bool debug_on(void)
{
	static int on = -1;

	if (on < 0) {
		const char *e = getenv("MT6897_VA_DEBUG");

		on = e && *e && *e != '0';
	}
	return on;
}

__attribute__((format(printf, 1, 2)))
static void dbg(const char *fmt, ...)
{
	va_list ap;

	if (!debug_on())
		return;
	fputs("mt6897-va: ", stderr);
	va_start(ap, fmt);
	vfprintf(stderr, fmt, ap);
	va_end(ap);
	fputc('\n', stderr);
}

static uint64_t now_ms(void)
{
	struct timespec ts;

	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static int xioctl(int fd, unsigned long req, void *arg)
{
	int r;

	do {
		r = ioctl(fd, req, arg);
	} while (r < 0 && errno == EINTR);
	return r;
}

static bool env_on(const char *name)
{
	const char *e = getenv(name);

	return e && *e && *e != '0';
}

static struct driver *drv(VADriverContextP ctx)
{
	return ctx->pDriverData;
}

/* Whether a video device that is in use is the decoder: 1, 0, or -1 if its name is not there to read */
static int is_decoder(int i)
{
	char path[64], name[32] = "";
	FILE *f;

	snprintf(path, sizeof(path), "/sys/class/video4linux/video%d/name", i);
	f = fopen(path, "re");
	if (!f)
		return -1;
	if (!fgets(name, sizeof(name), f))
		name[0] = 0;
	fclose(f);
	return !strncmp(name, DECODER_NAME, strlen(DECODER_NAME));
}

/* The decoder among the video devices: the number of the node is not fixed */
static int find_node(char *node, size_t len)
{
	const char *env = getenv("MT6897_VA_NODE");
	int i, maybe = -1;

	if (env && *env) {
		snprintf(node, len, "%s", env);
		return 0;
	}
	for (i = 0; i < 64; i++) {
		struct v4l2_capability cap;
		int fd, r = 0;

		snprintf(node, len, "/dev/video%d", i);
		fd = open(node, O_RDWR | O_NONBLOCK | O_CLOEXEC);
		if (fd < 0 && errno == EBUSY)	/* it lets in one at a time: somebody plays a video now */
			r = is_decoder(i);
		if (r > 0)
			return 0;
		if (r < 0 && maybe < 0)
			maybe = i;
		if (fd < 0)
			continue;
		r = xioctl(fd, VIDIOC_QUERYCAP, &cap);
		close(fd);
		if (!r && !strcmp((const char *)cap.driver, DECODER_NAME))
			return 0;
	}
	if (maybe >= 0)
		snprintf(node, len, "/dev/video%d", maybe);
	return maybe < 0 ? -1 : 0;
}

static uint32_t profile_fourcc(VAProfile profile)
{
	int i;

	for (i = 0; i < N_CODEC; i++)
		if (codecs[i].profile == profile)
			return codecs[i].fourcc;
	return 0;
}

/* The formats of surfaces for a profile: 8 bits, 10 bits or both */
static unsigned int profile_formats(VAProfile profile)
{
	switch ((int)profile) {
	case VAProfileVP9Profile2:
		return VA_RT_FORMAT_YUV420_10;
	case VAProfileHEVCMain10:
	case VAProfileAV1Profile0:
		return VA_RT_FORMAT_YUV420 | VA_RT_FORMAT_YUV420_10;
	default:
		return VA_RT_FORMAT_YUV420;
	}
}

/* Codecs whose frames come in the order of decoding, whatever the stream says */
static bool in_order(const struct context *c)
{
	return c->fourcc == V4L2_PIX_FMT_VP9 || c->fourcc == V4L2_PIX_FMT_AV1;
}

/* Handles */

static struct config *get_config(struct driver *d, VAConfigID id)
{
	unsigned int i = id - ID_CONFIG;

	return i < N_CONFIG && d->configs[i].used ? &d->configs[i] : NULL;
}

static struct context *get_context(struct driver *d, VAContextID id)
{
	unsigned int i = id - ID_CONTEXT;

	return i < N_CONTEXT && d->contexts[i].used ? &d->contexts[i] : NULL;
}

static struct surface *get_surface(struct driver *d, VASurfaceID id)
{
	unsigned int i = id - ID_SURFACE;

	return i < N_SURFACE && d->surfaces[i].used ? &d->surfaces[i] : NULL;
}

static struct buffer *get_buffer(struct driver *d, VABufferID id)
{
	unsigned int i = id - ID_BUFFER;

	return i < N_BUFFER && d->buffers[i].used ? &d->buffers[i] : NULL;
}

static struct image *get_image(struct driver *d, VAImageID id)
{
	unsigned int i = id - ID_IMAGE;

	return i < N_IMAGE && d->images[i].used ? &d->images[i] : NULL;
}

/* The context a surface still decodes into, if that context is alive */
static struct context *surface_context(struct driver *d, struct surface *s)
{
	struct context *c;

	if (s->ctx < 0)
		return NULL;
	c = &d->contexts[s->ctx];
	return c->used && c->gen == s->ctx_gen ? c : NULL;
}

/* Surfaces that own their memory */

static uint32_t up(uint32_t v, uint32_t to)
{
	return (v + to - 1) / to * to;
}

/* Memory for @s, laid out as the decoder is expected to write its frames */
static int surface_own(VADriverContextP ctx, struct driver *d, struct surface *s)
{
	const struct drm_state *drm = ctx->drm_state;
	struct drm_panthor_bo_create bo = { .flags = DRM_PANTHOR_BO_WB_MMAP };
	struct drm_prime_handle prime = { .flags = DRM_CLOEXEC | DRM_RDWR, .fd = -1 };
	struct drm_gem_close gem = { 0 };
	struct context *c = surface_context(d, s);
	uint32_t fourcc = c ? c->fourcc : s->fourcc;
	uint32_t lines = FRAME_LINES;
	uint64_t best = 0;
	int r, i;

	if (!drm || drm->fd < 0)
		return -1;
	/* Nothing names the codec of an unattached surface, so fall back to the newest open config */
	if (!fourcc) {
		for (i = 0; i < N_CONFIG; i++) {
			if (d->configs[i].used && d->configs[i].seq >= best) {
				best = d->configs[i].seq;
				fourcc = profile_fourcc(d->configs[i].profile);
			}
		}
	}
	if (fourcc == V4L2_PIX_FMT_H264)
		lines = FRAME_LINES_H264;
	s->stride = up(s->width, FRAME_STRIDE) << s->ten;
	s->lines = up(s->height, lines);
	s->size = s->stride * s->lines * 3 / 2;
	bo.size = s->size;
	if (xioctl(drm->fd, DRM_IOCTL_PANTHOR_BO_CREATE, &bo) < 0) {
		dbg("memory for a surface: %s", strerror(errno));
		return -1;
	}
	prime.handle = gem.handle = bo.handle;
	r = xioctl(drm->fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &prime);
	if (r < 0)
		dbg("memory of a surface as a dma-buf: %s", strerror(errno));
	xioctl(drm->fd, DRM_IOCTL_GEM_CLOSE, &gem);	/* the dma-buf keeps the memory */
	if (r < 0)
		return -1;
	s->fd = prime.fd;
	s->own = ++d->owns;
	return 0;
}

/*
 * Memory from outside for @s. Only what vaExportSurfaceHandle() gave away comes
 * back like this: Chromium keeps its frames when it makes new surfaces.
 */
static int surface_import(struct driver *d, struct surface *s, const VASurfaceAttribExternalBuffers *e)
{
	uint32_t stride = e->pitches[0], lines = stride ? e->offsets[1] / stride : 0;
	off_t size;
	int fd;

	if (e->pixel_format != (s->ten ? VA_FOURCC_P010 : VA_FOURCC_NV12) || e->num_planes != 2 || e->num_buffers != 1 || !e->buffers ||
	    e->offsets[0] || !stride || e->pitches[1] != stride || e->offsets[1] % stride ||
	    stride < (uint32_t)s->width << s->ten || stride > 2u * MAX_W << s->ten ||
	    lines < (uint32_t)s->height || lines > 2 * MAX_H || stride % (2 << s->ten) || lines % 2)
		return -1;
	fd = fcntl((int)e->buffers[0], F_DUPFD_CLOEXEC, 0);
	if (fd < 0)
		return -1;
	size = lseek(fd, 0, SEEK_END);
	if (size < (off_t)(stride * lines * 3 / 2) || size > UINT32_MAX) {
		close(fd);
		return -1;
	}
	s->stride = stride;
	s->lines = lines;
	s->size = size;
	s->fd = fd;
	s->own = ++d->owns;
	return 0;
}

static int cpu_access(int fd, uint64_t flags)
{
	struct dma_buf_sync sync = { .flags = flags };
	int r, n = 0;

	do {
		r = xioctl(fd, DMA_BUF_IOCTL_SYNC, &sync);
	} while (r < 0 && errno == EAGAIN && n++ < 10);
	return r;
}

/* A frame of @c into the memory of @s, whatever the two layouts are */
static int surface_copy(struct context *c, struct surface *s, int cap_fd)
{
	uint32_t w = s->stride < c->stride ? s->stride : c->stride;
	uint32_t h = s->lines < c->lines ? s->lines : c->lines, y;
	const uint8_t *src = mmap(NULL, c->size, PROT_READ, MAP_SHARED, cap_fd, 0);
	uint8_t *dst = mmap(NULL, s->size, PROT_READ | PROT_WRITE, MAP_SHARED, s->fd, 0);
	bool from = src != MAP_FAILED && !cpu_access(cap_fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
	bool to = dst != MAP_FAILED && !cpu_access(s->fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE);
	int r = from && to ? 0 : -1;

	if (!r) {
		for (y = 0; y < h; y++)
			memcpy(dst + (size_t)y * s->stride, src + (size_t)y * c->stride, w);
		for (y = 0; y < h / 2; y++)
			memcpy(dst + (size_t)(s->lines + y) * s->stride,
			       src + (size_t)(c->lines + y) * c->stride, w);
	}
	if (to && cpu_access(s->fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE) < 0)
		r = -1;
	if (from)
		cpu_access(cap_fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
	if (src != MAP_FAILED)
		munmap((void *)src, c->size);
	if (dst != MAP_FAILED)
		munmap(dst, s->size);
	return r;
}

/* The decoder */

/* Give the decoder the memory of @s for a frame */
static int queue_own(struct context *c, struct surface *s)
{
	struct v4l2_plane pl = { 0 };
	struct v4l2_buffer b = {
		.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, .memory = V4L2_MEMORY_DMABUF,
		.length = 1, .m.planes = &pl,
	};
	struct pollfd gpu = { .fd = s->fd, .events = POLLOUT };
	uint64_t now = now_ms(), end = now + FENCE_WAIT_MS;
	int i, r, slot = -1;

	if (!s->own || s->ten != c->ten || s->stride != c->stride || s->lines != c->lines || s->size < c->size) {
		dbg("a surface with another layout in the middle of the stream");
		return -1;
	}
	/* The number it had before, so that the kernel keeps its mapping, or the one not used for longest */
	for (i = 0; i < c->ncap; i++) {
		if (c->slot_busy[i])
			continue;
		if (c->slot_own[i] == s->own) {
			slot = i;
			break;
		}
		if (slot < 0 || c->slot_used[i] < c->slot_used[slot])
			slot = i;
	}
	if (slot < 0)
		return -1;
	/* The GPU may still read the last frame in it */
	do {
		r = poll(&gpu, 1, end > now ? (int)(end - now) : 0);
		now = now_ms();
	} while (r < 0 && errno == EINTR);
	if (r <= 0 || !(gpu.revents & POLLOUT)) {
		dbg("the GPU still uses the memory of a surface");
		return -1;
	}
	b.index = slot;
	pl.m.fd = s->fd;
	pl.length = s->size;
	if (xioctl(c->fd, VIDIOC_QBUF, &b) < 0) {
		dbg("queue the memory of a surface: %s", strerror(errno));
		return -1;
	}
	c->slot_own[slot] = s->own;
	c->slot_used[slot] = c->seq;
	c->slot_busy[slot] = true;
	c->queued++;
	s->queued = true;
	return 0;
}

static int queue_cap(struct context *c, int i)
{
	struct v4l2_plane pl = { 0 };
	struct v4l2_buffer b = {
		.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, .memory = V4L2_MEMORY_MMAP,
		.index = i, .length = 1, .m.planes = &pl,
	};

	if (xioctl(c->fd, VIDIOC_QBUF, &b) < 0) {
		dbg("queue frame buffer %d: %s", i, strerror(errno));
		return -1;
	}
	c->queued++;
	return 0;
}

static int export_cap(struct context *c, int i)
{
	struct v4l2_exportbuffer e = {
		.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, .index = i, .flags = O_RDONLY | O_CLOEXEC,
	};

	if (xioctl(c->fd, VIDIOC_EXPBUF, &e) < 0) {
		dbg("export frame buffer %d: %s", i, strerror(errno));
		return -1;
	}
	c->cap_fd[i] = e.fd;
	return 0;
}

/* One more frame buffer, for when every one is held by a surface */
static int add_cap(struct context *c)
{
	struct v4l2_create_buffers cb = {
		.count = 1, .memory = V4L2_MEMORY_MMAP, .format = c->cap_fmt,
	};

	if (c->ncap >= N_CAP)
		return -1;
	if (xioctl(c->fd, VIDIOC_CREATE_BUFS, &cb) < 0 || cb.count < 1 || (int)cb.index != c->ncap) {
		dbg("one more frame buffer: %s", strerror(errno));
		return -1;
	}
	if (export_cap(c, c->ncap) < 0)
		return -1;
	c->ncap++;
	return queue_cap(c, c->ncap - 1);
}

/* The decoder has read the headers: it now says what its frames look like */
static int start_capture(struct driver *d, struct context *c)
{
	struct surface *s = c->first >= 0 ? &d->surfaces[c->first] : NULL;
	struct v4l2_format *f = &c->cap_fmt;
	struct v4l2_requestbuffers rb = {
		.count = N_CAP_FIRST, .type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, .memory = V4L2_MEMORY_MMAP,
	};
	int type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
	unsigned int i;

	memset(f, 0, sizeof(*f));
	f->type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
	if (xioctl(c->fd, VIDIOC_G_FMT, f) < 0)
		return -1;
	c->ten = f->fmt.pix_mp.pixelformat == V4L2_PIX_FMT_P010;
	if ((!c->ten && f->fmt.pix_mp.pixelformat != V4L2_PIX_FMT_NV12) || f->fmt.pix_mp.num_planes != 1) {
		dbg("frames are not plain NV12 or P010");
		return -1;
	}
	if (s && s->ten != c->ten) {
		dbg("frames of %d bits for surfaces of %d", c->ten ? 10 : 8, s->ten ? 10 : 8);
		return -1;
	}
	c->stride = f->fmt.pix_mp.plane_fmt[0].bytesperline;
	c->lines = f->fmt.pix_mp.height;
	c->size = f->fmt.pix_mp.plane_fmt[0].sizeimage;
	if (c->stride < (uint32_t)c->width << c->ten || c->lines < (uint32_t)c->height ||
	    (uint64_t)c->stride * c->lines * 3 / 2 > c->size) {
		dbg("frames of %ux%u in %u bytes do not hold %dx%d", c->stride, c->lines, c->size,
		    c->width, c->height);
		return -1;
	}
	c->import = s && s->own && s->stride == c->stride && s->lines == c->lines && s->size >= c->size &&
		    !env_on("MT6897_VA_COPY");
	if (c->import) {
		rb.memory = V4L2_MEMORY_DMABUF;
		rb.count = N_CAP;
	}
	if (xioctl(c->fd, VIDIOC_REQBUFS, &rb) < 0 || rb.count < 1)
		return -1;
	if (c->import)
		c->ncap = rb.count < N_CAP ? rb.count : N_CAP;
	for (i = 0; !c->import && i < rb.count && i < N_CAP; i++) {
		if (export_cap(c, i) < 0)
			return -1;
		c->ncap = i + 1;
		if (queue_cap(c, i) < 0)
			return -1;
	}
	if (xioctl(c->fd, VIDIOC_STREAMON, &type) < 0) {
		dbg("start of frames: %s", strerror(errno));
		return -1;
	}
	c->capturing = true;
	c->news = now_ms();
	dbg("frames %ux%u, %u bytes, %d buffers%s", c->stride, c->lines, c->size, c->ncap,
	    c->import ? " of the application" : s && s->own ? ", copied" : "");
	/* A first picture that is not shown has no frame: the memory would go to the next one */
	return c->import && s->state == S_PENDING ? queue_own(c, s) : 0;
}

static uint64_t tv_to_cookie(const struct timeval *tv)
{
	return (uint64_t)tv->tv_sec * 1000000 + tv->tv_usec;
}

/* A frame came out: it belongs to the surface whose picture carried its number */
static void frame_done(struct driver *d, struct context *c, int ci, int i, uint64_t cookie, bool bad)
{
	struct surface *s, *hit = NULL;
	int k;

	for (k = 0; k < N_SURFACE; k++) {
		s = &d->surfaces[k];
		if (!s->used || s->state != S_PENDING || s->ctx != ci || s->ctx_gen != c->gen)
			continue;
		if (s->cookie == cookie)
			hit = s;
		else if (s->cookie < cookie && in_order(c))
			s->state = S_FAILED;	/* frames come in order: this one was skipped */
	}
	if (c->import) {
		/* It has to be the surface whose memory this buffer was: a frame that is missing shifts the rest */
		c->slot_busy[i] = false;
		for (k = 0; k < N_SURFACE; k++)
			if (d->surfaces[k].used && d->surfaces[k].own == c->slot_own[i])
				d->surfaces[k].queued = false;
		if (hit && !bad && hit->own == c->slot_own[i]) {
			hit->state = S_READY;
			return;
		}
		dbg("a frame came in the memory of another surface, or damaged");
		if (hit)
			hit->state = S_FAILED;
		c->failed = true;
		return;
	}
	if (!hit || bad) {
		if (hit)
			hit->state = S_FAILED;
		queue_cap(c, i);
		return;
	}
	if (hit->ten != c->ten) {
		hit->state = S_FAILED;
		queue_cap(c, i);
		return;
	}
	if (hit->own) {
		hit->state = surface_copy(c, hit, c->cap_fd[i]) < 0 ? S_FAILED : S_READY;
		queue_cap(c, i);
		return;
	}
	hit->fd = fcntl(c->cap_fd[i], F_DUPFD_CLOEXEC, 0);
	if (hit->fd < 0) {
		hit->state = S_FAILED;
		queue_cap(c, i);
		return;
	}
	hit->cap = i;
	hit->stride = c->stride;
	hit->lines = c->lines;
	hit->size = c->size;
	hit->state = S_READY;
}

/* No frame comes any more for the pictures that still wait for one */
static void fail_pending(struct driver *d, struct context *c, int ci)
{
	int k;

	for (k = 0; k < N_SURFACE; k++) {
		struct surface *s = &d->surfaces[k];

		if (s->used && s->state == S_PENDING && s->ctx == ci && s->ctx_gen == c->gen)
			s->state = S_FAILED;
	}
}

static void take_frames(struct driver *d, struct context *c, int ci)
{
	while (c->capturing) {
		struct v4l2_plane pl = { 0 };
		struct v4l2_buffer b = {
			.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE,
			.memory = c->import ? V4L2_MEMORY_DMABUF : V4L2_MEMORY_MMAP,
			.length = 1, .m.planes = &pl,
		};

		if (xioctl(c->fd, VIDIOC_DQBUF, &b) < 0)
			return;
		c->queued--;
		c->news = now_ms();
		if ((int)b.index >= c->ncap)
			continue;
		if (!pl.bytesused && !c->import) {	/* the empty buffer at the end of a stream */
			queue_cap(c, b.index);
			if (c->drain == D_SENT && b.flags & V4L2_BUF_FLAG_LAST) {
				c->drain = D_DONE;
				fail_pending(d, c, ci);
			}
			continue;
		}
		frame_done(d, c, ci, b.index, tv_to_cookie(&b.timestamp), b.flags & V4L2_BUF_FLAG_ERROR);
	}
}

/* Stream buffers the decoder has read are free again */
static void take_stream_buffers(struct driver *d, struct context *c, int ci)
{
	for (;;) {
		struct v4l2_plane pl = { 0 };
		struct v4l2_buffer b = {
			.type = V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, .memory = V4L2_MEMORY_MMAP,
			.length = 1, .m.planes = &pl,
		};
		int k;

		if (xioctl(c->fd, VIDIOC_DQBUF, &b) < 0)
			return;
		c->news = now_ms();
		if ((int)b.index < c->nout)
			c->out_busy[b.index] = false;
		if (!(b.flags & V4L2_BUF_FLAG_ERROR))
			continue;
		/* The decoder could not read it: no frame will come for it, and the memory for it stays queued */
		c->failed |= c->import;
		for (k = 0; k < N_SURFACE; k++) {
			struct surface *s = &d->surfaces[k];

			if (s->used && s->state == S_PENDING && s->ctx == ci && s->ctx_gen == c->gen &&
			    s->cookie == tv_to_cookie(&b.timestamp))
				s->state = S_FAILED;
		}
	}
}

static void take_events(struct driver *d, struct context *c)
{
	struct v4l2_event ev;

	while (!xioctl(c->fd, VIDIOC_DQEVENT, &ev)) {
		if (ev.type != V4L2_EVENT_SOURCE_CHANGE)
			continue;
		if (c->capturing) {
			/* The application makes a new context for a new size */
			dbg("the picture changed in the middle of the stream");
			c->failed = true;
		} else if (start_capture(d, c) < 0) {
			c->failed = true;
		}
	}
}

/*
 * Wait for the decoder for at most @timeout_ms and take what it has.
 * Returns 0 after a timeout, -1 when there is nothing to wait for.
 */
static int pump(struct driver *d, struct context *c, int timeout_ms, bool want_out)
{
	int ci = c - d->contexts;
	struct pollfd p = {
		.fd = c->fd,
		.events = POLLPRI | (c->capturing ? POLLIN : 0) | (want_out ? POLLOUT : 0),
	};
	int r = poll(&p, 1, timeout_ms);

	if (r < 0)
		return errno == EINTR ? 1 : -1;
	if (!r)
		return 0;
	take_events(d, c);
	take_frames(d, c, ci);
	take_stream_buffers(d, c, ci);
	if (!(p.revents & (POLLPRI | POLLIN | POLLOUT)))
		return -1;	/* nothing is queued on either side */
	return 1;
}

static bool grow(uint8_t **p, size_t *cap, size_t want)
{
	uint8_t *q;

	if (want <= *cap)
		return true;
	q = realloc(*p, want * 2);
	if (!q)
		return false;
	*p = q;
	*cap = want * 2;
	return true;
}

static void history_clear(struct context *c)
{
	c->history.len = 0;
	c->history.n = 0;
	c->history.point = 0;
	c->history.broken = false;
}

static void history_free(struct context *c)
{
	free(c->history.data);
	free(c->history.units);
	memset(&c->history, 0, sizeof(c->history));
}

static void history_add(struct context *c, const struct picture *p, const uint8_t *data, size_t len, uint64_t cookie)
{
	struct history *h = &c->history;

	if (p->cra) {
		/* It gets its parameter sets here, which the decoder has already */
		data = p->cra;
		len = p->cra_len;
		if (h->broken)
			h->n = h->len = 0;
		h->point = h->n + 1;
	} else if (h->broken && !h->point) {
		return;
	}
	if (!h->units)
		h->units = calloc(HISTORY_UNITS, sizeof(*h->units));
	if (!h->units || h->n >= HISTORY_UNITS || h->len + len > HISTORY_MAX || !grow(&h->data, &h->cap, h->len + len)) {
		dbg("too much since the last key frame: this context keeps its session");
		history_free(c);
		h->broken = true;
		return;
	}
	memcpy(h->data + h->len, data, len);
	h->units[h->n++] = (struct unit){ .offset = h->len, .len = len, .cookie = cookie, .leading = p->leading };
	h->len += len;
}

/*
 * Many HEVC streams have one IDR picture only, and then CRA pictures. The pictures
 * that are shown before a CRA picture may need older ones, but nothing after them
 * needs those or them. So with the first picture after them the stream can begin at
 * the CRA picture. Returns whether that is now.
 */
static bool history_point(struct context *c, const struct picture *p)
{
	struct history *h = &c->history;
	size_t from;
	int i, n = 0;

	if (!h->point || p->leading || p->cra || p->start)
		return false;
	from = h->units[h->point - 1].offset;
	memmove(h->data, h->data + from, h->len - from);
	for (i = h->point - 1; i < h->n; i++) {
		if (h->units[i].leading)
			continue;
		h->units[n] = h->units[i];
		h->units[n++].offset -= from;
	}
	h->n = n;
	h->len -= from;
	h->point = 0;
	h->broken = false;
	return true;
}

/* The software decoder: the frame goes into the surface that waits for it at once */
static int submit_soft(struct driver *d, struct context *c, const uint8_t *data, size_t len, uint64_t cookie)
{
	const struct AVFrame *f = soft_decode(c->soft, data, len);
	int ci = c - d->contexts, k;
	struct surface *s = NULL;
	uint8_t *dst;

	c->news = now_ms();
	if (!f)
		return 0;
	for (k = 0; k < N_SURFACE && !s; k++) {
		s = &d->surfaces[k];
		if (!s->used || s->state != S_PENDING || s->ctx != ci || s->ctx_gen != c->gen || s->cookie != cookie)
			s = NULL;
	}
	if (!s)
		return 0;	/* an old picture once more */
	s->state = S_FAILED;
	if (s->fd < 0) {
		/* Memory for this frame only: the surface does not own it, as with a buffer of the decoder */
		if (surface_own(d->va, d, s) < 0)
			return -1;
		s->own = 0;
	}
	dst = mmap(NULL, s->size, PROT_READ | PROT_WRITE, MAP_SHARED, s->fd, 0);
	if (dst == MAP_FAILED)
		return -1;
	if (!cpu_access(s->fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE)) {
		if (!soft_write(f, dst, s->stride, s->lines, s->ten))
			s->state = S_READY;
		if (cpu_access(s->fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE) < 0)
			s->state = S_FAILED;
	}
	munmap(dst, s->size);
	return s->state == S_READY ? 0 : -1;
}

/* Queue @len bytes of the stream with the number @cookie */
static int submit_only(struct driver *d, struct context *c, const uint8_t *data, size_t len, uint64_t cookie)
{
	int ci = c - d->contexts;
	uint64_t end = now_ms() + SUBMIT_WAIT_MS;
	struct v4l2_plane pl = { 0 };
	struct v4l2_buffer b = {
		.type = V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, .memory = V4L2_MEMORY_MMAP,
		.length = 1, .m.planes = &pl,
	};
	int slot;

	if (c->soft)
		return submit_soft(d, c, data, len, cookie);
	if (!len || len > c->out_len) {
		dbg("a picture of %zu bytes does not fit in %zu", len, c->out_len);
		return -1;
	}
	for (;;) {
		take_stream_buffers(d, c, ci);
		if (c->failed)
			return -1;
		for (slot = 0; slot < c->nout && c->out_busy[slot]; slot++)
			;
		if (slot < c->nout)
			break;
		if (now_ms() >= end) {
			dbg("no free stream buffer");
			return -1;
		}
		if (pump(d, c, 20, true) < 0)
			usleep(1000);
	}
	memcpy(c->out_map[slot], data, len);
	b.index = slot;
	pl.bytesused = len;
	b.timestamp.tv_sec = cookie / 1000000;
	b.timestamp.tv_usec = cookie % 1000000;
	if (xioctl(c->fd, VIDIOC_QBUF, &b) < 0) {
		dbg("queue stream buffer: %s", strerror(errno));
		return -1;
	}
	c->out_busy[slot] = true;
	c->news = now_ms();
	return 0;
}

/* The same, for a picture that comes from the application: it may be needed again */
static int submit(struct driver *d, struct context *c, const struct picture *p, const uint8_t *data, size_t len,
		  uint64_t cookie)
{
	int r = submit_only(d, c, data, len, cookie);

	if (!r)
		history_add(c, p, data, len, cookie);
	return r;
}

static int count_pending(struct driver *d, struct context *c)
{
	int ci = c - d->contexts, n = 0, k;

	for (k = 0; k < N_SURFACE; k++) {
		struct surface *s = &d->surfaces[k];

		n += s->used && s->state == S_PENDING && s->ctx == ci && s->ctx_gen == c->gen;
	}
	return n;
}

/* Every picture that waits for its frame needs a buffer the decoder can fill */
static void feed_frames(struct driver *d, struct context *c, int extra)
{
	int pending = count_pending(d, c) + extra, ci = c - d->contexts, k;

	for (k = 0; c->import && c->capturing && k < N_SURFACE; k++) {
		struct surface *s = &d->surfaces[k];

		if (!s->used || s->state != S_PENDING || s->ctx != ci || s->ctx_gen != c->gen || s->queued)
			continue;
		if (queue_own(c, s) < 0)
			c->failed = true;
	}
	if (c->import || c->soft)
		return;
	while (c->capturing && c->queued < pending && !add_cap(c))
		;
}

/*
 * Have an H.264 or HEVC decoder put out what it holds back. VP9 and AV1 have
 * nothing like that: their frames come in the order of decoding.
 */
static void drain(struct driver *d, struct context *c)
{
	struct v4l2_decoder_cmd cmd = { .cmd = V4L2_DEC_CMD_STOP };

	if (in_order(c) || c->drain != D_NO || !c->capturing || c->failed || c->soft)
		return;
	if (c->import) {	/* the application has the frame already, in its idea: too late */
		dbg("the decoder holds a frame back");
		c->failed = true;
		return;
	}
	feed_frames(d, c, 1);	/* one more for the empty buffer at the end */
	if (xioctl(c->fd, VIDIOC_DECODER_CMD, &cmd) < 0) {
		dbg("drain: %s", strerror(errno));
		c->failed = true;
		return;
	}
	dbg("the decoder holds frames back: drained");
	c->drain = D_SENT;
	c->news = now_ms();
}

/*
 * An AV1 picture as a temporal unit in c->es, behind the last picture if that
 * has to be decoded again. Returns its length, or 0.
 */
static size_t av1_unit(struct context *c, const struct av1_pic *a, unsigned int refresh, const char **why)
{
	size_t len = 0, n;

	*why = "no memory";
	if (!grow(&c->es, &c->es_cap, 2 * AV1_HEAD_MAX + c->again_len + a->len))
		return 0;
	if (refresh == 0xff && av1_starts(a)) {
		memcpy(c->es, c->sps, c->sps_len);	/* the delimiter is in it */
		len = c->sps_len;
	} else {
		memcpy(c->es, "\x12", 2);
		len = 2;
	}
	if (c->again_len)
		memcpy(c->es + len, c->again, c->again_len);
	len += c->again_len;
	c->again_len = 0;
	n = av1_frame(a, c->slots, refresh, true, c->es + len, c->es_cap - len, why);
	if (!n)
		return 0;
	av1_store(a, c->slots, refresh);
	return len + n;
}

/* Send the picture that was held back, now that it is known where it goes (@refresh), or without keeping it */
static void av1_send_held(struct driver *d, struct context *c, unsigned int refresh, int state)
{
	const char *why;
	size_t len;

	if (c->last_state != L_HELD)
		return;
	c->last_state = state;
	if (c->failed)
		return;
	len = av1_unit(c, &c->last, refresh, &why);
	if (!len) {
		dbg("refused: %s", why);
		c->failed = true;	/* the pictures after it may refer to it */
		return;
	}
	feed_frames(d, c, 0);
	if (submit(d, c, &(struct picture){ 0 }, c->es, len, c->last_cookie) < 0)
		c->failed = true;
}

/* Wait for the frames of the pictures already sent */
static void context_settle(struct driver *d, struct context *c, int timeout_ms)
{
	uint64_t end = now_ms() + timeout_ms;
	int r, i;

	av1_send_held(d, c, 0, L_NONE);
	while (count_pending(d, c) && c->capturing && !c->failed && now_ms() < end) {
		bool busy = false;

		r = pump(d, c, 10, false);
		if (r < 0)
			return;
		take_stream_buffers(d, c, c - d->contexts);
		for (i = 0; i < c->nout; i++)
			busy |= c->out_busy[i];
		if (!r && !busy)
			drain(d, c);
	}
}

static void context_close(struct driver *d, struct context *c)
{
	int ci = c - d->contexts, type, i;

	/* Pictures already sent may be shown after the context is gone */
	context_settle(d, c, CLOSE_WAIT_MS);
	if (c->fourcc == V4L2_PIX_FMT_AV1)
		dbg("%u pictures, %u held back, %u decoded twice", c->num_pics, c->num_held, c->num_again);

	for (i = 0; i < N_SURFACE; i++) {
		struct surface *s = &d->surfaces[i];

		if (!s->used || s->ctx != ci || s->ctx_gen != c->gen)
			continue;
		if (s->state == S_PENDING)
			s->state = S_FAILED;
		s->queued = false;
		s->cap = -1;	/* the frame lives on in its dma-buf */
		s->ctx = -1;
	}
	if (c->fd >= 0) {
		type = V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE;
		xioctl(c->fd, VIDIOC_STREAMOFF, &type);
		type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
		xioctl(c->fd, VIDIOC_STREAMOFF, &type);
		for (i = 0; i < c->nout; i++)
			if (c->out_map[i])
				munmap(c->out_map[i], c->out_len);
		for (i = 0; i < c->ncap && !c->import; i++)
			close(c->cap_fd[i]);
		close(c->fd);
	}
	free(c->au);
	free(c->slices);
	free(c->es);
	free(c->av1.tiles);
	free(c->last.tiles);
	free(c->again);
	history_free(c);
	soft_close(c->soft);
	memset(c, 0, sizeof(*c));
}

static void context_detach(struct driver *d, struct context *c);

/* A session for @c. If there is none, @c is as before */
static VAStatus context_open(struct driver *d, struct context *c)
{
	struct v4l2_format f = { .type = V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE };
	struct v4l2_requestbuffers rb = {
		.count = N_OUT, .type = V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, .memory = V4L2_MEMORY_MMAP,
	};
	struct v4l2_event_subscription sub = { .type = V4L2_EVENT_SOURCE_CHANGE };
	int type = V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE;
	unsigned int i;

	c->fd = open(d->node, O_RDWR | O_NONBLOCK | O_CLOEXEC);
	if (c->fd < 0) {
		dbg("%s: %s", d->node, strerror(errno));
		return errno == EBUSY ? VA_STATUS_ERROR_HW_BUSY : VA_STATUS_ERROR_OPERATION_FAILED;
	}
	f.fmt.pix_mp.pixelformat = c->fourcc;
	f.fmt.pix_mp.width = c->width;
	f.fmt.pix_mp.height = c->height;
	f.fmt.pix_mp.num_planes = 1;
	/* A key frame has to fit: the decoder keeps this between one and eight megabytes */
	f.fmt.pix_mp.plane_fmt[0].sizeimage = (uint32_t)c->width * c->height;
	if (xioctl(c->fd, VIDIOC_S_FMT, &f) < 0 || f.fmt.pix_mp.pixelformat != c->fourcc ||
	    xioctl(c->fd, VIDIOC_REQBUFS, &rb) < 0 || rb.count < 2 ||
	    xioctl(c->fd, VIDIOC_SUBSCRIBE_EVENT, &sub) < 0)
		goto fail;
	c->out_len = f.fmt.pix_mp.plane_fmt[0].sizeimage;
	for (i = 0; i < rb.count && i < N_OUT; i++) {
		struct v4l2_plane pl = { 0 };
		struct v4l2_buffer b = {
			.type = V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, .memory = V4L2_MEMORY_MMAP,
			.index = i, .length = 1, .m.planes = &pl,
		};
		void *map;

		if (xioctl(c->fd, VIDIOC_QUERYBUF, &b) < 0 || pl.length < c->out_len)
			goto fail;
		map = mmap(NULL, c->out_len, PROT_READ | PROT_WRITE, MAP_SHARED, c->fd, pl.m.mem_offset);
		if (map == MAP_FAILED)
			goto fail;
		c->out_map[i] = map;
		c->nout = i + 1;
	}
	/* This is where the decoder takes its one session: busy if another has it */
	if (xioctl(c->fd, VIDIOC_STREAMON, &type) < 0) {
		VAStatus st = errno == EBUSY ? VA_STATUS_ERROR_HW_BUSY : VA_STATUS_ERROR_OPERATION_FAILED;

		dbg("start of the stream: %s", strerror(errno));
		context_detach(d, c);
		return st;
	}
	return VA_STATUS_SUCCESS;
fail:
	dbg("set-up of the decoder: %s", strerror(errno));
	context_detach(d, c);
	return VA_STATUS_ERROR_OPERATION_FAILED;
}

/* End the session of a context that lives on */
static void context_detach(struct driver *d, struct context *c)
{
	struct context old = *c;

	c->au = c->es = c->again = NULL;
	c->av1.tiles = c->last.tiles = NULL;
	c->slices = NULL;
	memset(&c->history, 0, sizeof(c->history));
	context_close(d, c);

	*c = old;
	c->gen = ++d->gen;
	c->fd = -1;
	c->nout = c->ncap = c->queued = 0;
	memset(c->out_busy, 0, sizeof(c->out_busy));
	c->capturing = c->import = c->replayed = false;
	c->soft = NULL;
	memset(c->slot_own, 0, sizeof(c->slot_own));
	memset(c->slot_used, 0, sizeof(c->slot_used));
	memset(c->slot_busy, 0, sizeof(c->slot_busy));
	c->drain = D_NO;
}

/* The session did not come, but the application still has the number of the context */
static int context_lost(struct context *c)
{
	c->used = true;
	c->failed = true;
	c->parked = false;
	c->fd = -1;
	return -1;
}

static unsigned int env_ms(const char *name, unsigned int otherwise)
{
	const char *e = getenv(name);

	return e && *e ? strtoul(e, NULL, 10) : otherwise;
}

/* The file stays open from the start: later the sandbox of a browser may forbid to open it */
static int open_panel(void)
{
	const char *e = getenv("MT6897_VA_PANEL");
	glob_t g;
	int fd = -1;

	if (e && *e)
		return open(e, O_RDONLY | O_CLOEXEC);
	if (!glob("/sys/class/drm/card*-DSI-*/enabled", 0, NULL, &g) && g.gl_pathc)
		fd = open(g.gl_pathv[0], O_RDONLY | O_CLOEXEC);
	globfree(&g);
	return fd;
}

static bool panel_on(const struct driver *d)
{
	char b[8];

	return d->panel < 0 || pread(d->panel, b, sizeof(b), 0) < 7 || !memcmp(b, "enabled", 7);
}

/* Take the session from @c, if it is at rest and can go on later as if nothing had been */
static bool context_park(struct driver *d, struct context *c)
{
	if (c->target >= 0 || now_ms() < c->last_use + env_ms("MT6897_VA_REST", REST_MS))
		return false;
	if (c->failed) {	/* it only waits for its end */
		context_detach(d, c);
		return true;
	}
	if (c->last_state == L_HELD || c->history.broken)
		return false;
	pump(d, c, 0, false);
	if (c->failed || count_pending(d, c))
		return false;
	dbg("context %d gives its session away, %d pictures and %zu bytes kept", (int)(c - d->contexts), c->history.n,
	    c->history.len);
	context_detach(d, c);
	c->parked = true;
	return true;
}

/* Gives the session of a context without work away, so that the decoder has no power for it */
static void *idle_thread(void *arg)
{
	struct driver *d = arg;
	unsigned int idle = env_ms("MT6897_VA_IDLE", IDLE_MS);

	pthread_mutex_lock(&d->lock);
	while (!d->stop) {
		uint64_t next = 0, due;
		int i;

		for (i = 0; i < N_CONTEXT; i++) {
			struct context *c = &d->contexts[i];

			if (!c->used || c->fd < 0)
				continue;
			due = c->last_use + idle;
			if (now_ms() >= due) {
				if (context_park(d, c))
					continue;
				due = now_ms() + idle + 1;	/* not now: look again later */
			}
			if (!next || due < next)
				next = due;
		}
		if (next) {
			struct timespec ts = { .tv_sec = next / 1000, .tv_nsec = next % 1000 * 1000000 };

			pthread_cond_timedwait(&d->opened, &d->lock, &ts);
		} else {
			pthread_cond_wait(&d->opened, &d->lock);
		}
	}
	pthread_mutex_unlock(&d->lock);
	return NULL;
}

/* A context has a session: from now on somebody has to look whether it uses it */
static void idle_watch(struct driver *d)
{
	if (!d->idle_runs)
		d->idle_runs = !pthread_create(&d->idle, NULL, idle_thread, d);
	pthread_cond_signal(&d->opened);
}

/* Whether the one session is free for @want, as far as this driver has it */
static bool make_room(struct driver *d, struct context *want)
{
	int i;

	if (!panel_on(d)) {
		dbg("the built-in screen is off: no session now");
		return false;
	}
	for (i = 0; i < N_CONTEXT; i++) {
		struct context *c = &d->contexts[i];

		if (c != want && c->used && c->fd >= 0 && !context_park(d, c)) {
			dbg("context %d plays: no session for another one", i);
			return false;
		}
	}
	return true;
}

/* After the first picture: wait until the decoder has read the headers and frames can flow */
static int wait_headers(struct driver *d, struct context *c)
{
	uint64_t end = now_ms() + HEADER_WAIT_MS;
	int k;

	while (!c->capturing && !c->failed) {
		bool busy = false;

		if (now_ms() >= end) {
			dbg("the decoder did not find the headers in time");
			c->failed = true;
			break;
		}
		if (pump(d, c, 50, true) < 0)
			usleep(1000);
		for (k = 0; k < c->nout; k++)
			busy |= c->out_busy[k];
		if (!c->capturing && !busy) {
			dbg("no headers in the first picture");
			return -1;
		}
	}
	return c->failed ? -1 : 0;
}

static bool picture_starts(const struct context *c);

/* Go on without a session */
static bool context_soft(struct driver *d, struct context *c)
{
	const char *why;

	c->soft = soft_open(c->fourcc, &why);
	if (!c->soft) {
		dbg("no way to go on: %s", why);
		return false;
	}
	dbg("context %d goes on in software", (int)(c - d->contexts));
	c->out_len = MAX_UNIT;
	c->capturing = true;
	c->fd = -1;
	return true;
}

/* A session for a context that is in use, or else the software decoder: another context or program may have the session */
static int context_again(struct driver *d, struct context *c)
{
	VAStatus st = make_room(d, c) ? context_open(d, c) : VA_STATUS_ERROR_HW_BUSY;

	if (st == VA_STATUS_SUCCESS) {
		c->last_use = now_ms();
		idle_watch(d);
	}
	if (st == VA_STATUS_SUCCESS || context_soft(d, c))
		return 0;
	return context_lost(c);
}

/*
 * A new session with the decoder for the same context, before a picture that
 * needs nothing from the old one. The kernel driver does not take another
 * sequence in the middle of a stream.
 */
static int context_restart(struct driver *d, struct context *c)
{
	dbg("the decoder starts anew");
	context_settle(d, c, SUBMIT_WAIT_MS);
	context_detach(d, c);
	return context_again(d, c);
}

/* A session again for a context that gave its own away, with the decoder where it was */
static int context_unpark(struct driver *d, struct context *c)
{
	uint64_t begin = now_ms();
	int i;

	if (context_again(d, c) < 0)
		return -1;
	c->parked = false;
	c->first = -1;
	if (picture_starts(c)) {
		history_clear(c);
		return 0;
	}
	/* Nobody waits for these frames: their buffers go straight back */
	for (i = 0; i < c->history.n; i++) {
		const struct unit *u = &c->history.units[i];

		if (submit_only(d, c, c->history.data + u->offset, u->len, u->cookie) < 0 ||
		    (!c->capturing && wait_headers(d, c) < 0)) {
			dbg("the old pictures do not decode again");
			c->failed = true;
			return -1;
		}
		if (!c->soft)
			take_frames(d, c, c - d->contexts);
	}
	c->replayed = c->history.n > 0 && !c->soft;
	dbg("context %d goes on, %d pictures decoded once more in %d ms", (int)(c - d->contexts), c->history.n,
	    (int)(now_ms() - begin));
	return 0;
}

/* What a surface holds goes away, and its frame buffer goes back to the decoder. Its own memory stays */
static void surface_release(struct driver *d, struct surface *s)
{
	struct context *c = surface_context(d, s);

	if (s->own) {
		s->state = S_EMPTY;
		return;
	}
	if (s->fd >= 0)
		close(s->fd);
	s->fd = -1;
	if (s->cap >= 0 && c && c->capturing)
		queue_cap(c, s->cap);
	s->cap = -1;
	s->state = S_EMPTY;
}

/*
 * Wait for the frame of a surface. The lock is not held while nothing happens:
 * another thread may have the picture the decoder waits for. So after a call
 * everything the caller had looked up may be gone, except the surface, which is
 * checked here.
 */
static VAStatus surface_wait(struct driver *d, struct surface *s, uint64_t timeout_ms)
{
	uint64_t end = now_ms() + timeout_ms, cookie = s->cookie;
	bool waited = s->state == S_PENDING;
	unsigned int gen = s->ctx_gen;
	int ctx = s->ctx;

	while (s->used && s->state == S_PENDING && s->cookie == cookie && s->ctx == ctx && s->ctx_gen == gen) {
		struct context *c = surface_context(d, s);
		struct pollfd p = { .events = POLLIN | POLLPRI | POLLOUT };
		uint64_t now;
		int r;

		if (c && s->cookie == c->last_cookie)
			av1_send_held(d, c, 0, L_UNKEPT);
		if (s->state != S_PENDING)
			break;
		if (!c || c->failed || c->soft) {	/* in software it would be there already */
			s->state = S_FAILED;
			break;
		}
		r = pump(d, c, 0, true);
		if (s->state != S_PENDING)
			break;
		now = now_ms();
		if (now >= c->news + HOLD_MS)
			drain(d, c);
		if (now >= end)
			return VA_STATUS_ERROR_TIMEDOUT;
		p.fd = c->fd;
		pthread_mutex_unlock(&d->lock);
		/* Another thread may take the frame meanwhile: not for long */
		if (r < 0)
			usleep(1000);
		else if (!r)
			poll(&p, 1, end - now > 10 ? 10 : (int)(end - now));
		pthread_mutex_lock(&d->lock);
	}
	/*
	 * The context may be closed meanwhile (ffmpeg does it at the end of a stream,
	 * in another thread). That waits for the frames, and leaves them ready.
	 */
	if (!s->used || (waited && (s->cookie != cookie || (s->ctx != -1 && (s->ctx != ctx || s->ctx_gen != gen)))))
		return VA_STATUS_ERROR_INVALID_SURFACE;	/* it is another one now, or has another picture */
	return s->state == S_FAILED || (waited && s->state != S_READY) ? VA_STATUS_ERROR_DECODING_ERROR : VA_STATUS_SUCCESS;
}

/* The start of a VP9 frame: what the driver has to know about it */
struct vp9_head {
	bool show_existing, show, key;
	bool twelve;		/* 12 bits. Only a frame with a colour header says it */
	uint8_t refresh;
	int profile;
};

static int vp9_parse(const uint8_t *p, size_t len, struct vp9_head *h)
{
	unsigned int pos = 0;
#define BITS(n) ({ \
	unsigned int v_ = 0, n_ = (n); \
	while (n_--) { \
		if (pos / 8 >= len) \
			return -1; \
		v_ = v_ << 1 | ((p[pos / 8] >> (7 - pos % 8)) & 1); \
		pos++; \
	} \
	v_; })
	bool error_res, intra_only = false;

	memset(h, 0, sizeof(*h));
	if (BITS(2) != 2)
		return -1;
	h->profile = BITS(1);
	h->profile |= BITS(1) << 1;
	if (h->profile == 3)
		(void)BITS(1);
	h->show_existing = BITS(1);
	if (h->show_existing)
		return 0;
	h->key = !BITS(1);
	h->show = BITS(1);
	error_res = BITS(1);
	if (h->key) {
		h->refresh = 0xff;
		if (h->profile == 2) {
			if (BITS(24) != 0x498342)
				return -1;
			h->twelve = BITS(1);
		}
		return 0;
	}
	if (!h->show)
		intra_only = BITS(1);
	if (!error_res)
		(void)BITS(2);
	if (intra_only) {
		if (BITS(24) != 0x498342)
			return -1;
		if (h->profile == 2) {
			h->twelve = BITS(1);
			if (BITS(3) == 7)	/* RGB, not in this profile */
				return -1;
			(void)BITS(1);
		} else if (h->profile) {
			return -1;	/* more bits here: not a stream this driver takes */
		}
	}
	h->refresh = BITS(8);
	return 0;
#undef BITS
}

/* VA-API: what there is */

static VAStatus va_QueryConfigProfiles(VADriverContextP ctx, VAProfile *list, int *num)
{
	int i;

	(void)ctx;
	for (i = 0; i < N_CODEC; i++)
		list[i] = codecs[i].profile;
	*num = N_CODEC;
	return VA_STATUS_SUCCESS;
}

static VAStatus va_QueryConfigEntrypoints(VADriverContextP ctx, VAProfile profile, VAEntrypoint *list, int *num)
{
	(void)ctx;
	if (!profile_fourcc(profile))
		return VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
	list[0] = VAEntrypointVLD;
	*num = 1;
	return VA_STATUS_SUCCESS;
}

static unsigned int config_attrib(VAProfile profile, VAConfigAttribType type)
{
	switch (type) {
	case VAConfigAttribRTFormat:
		return profile_formats(profile);
	case VAConfigAttribMaxPictureWidth:
		return MAX_W;
	case VAConfigAttribMaxPictureHeight:
		return MAX_H;
	case VAConfigAttribDecSliceMode:
		return VA_DEC_SLICE_MODE_NORMAL;
	default:
		return VA_ATTRIB_NOT_SUPPORTED;
	}
}

static VAStatus va_GetConfigAttributes(VADriverContextP ctx, VAProfile profile, VAEntrypoint entrypoint,
				       VAConfigAttrib *attribs, int num)
{
	int i;

	(void)ctx;
	if (!profile_fourcc(profile))
		return VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
	if (entrypoint != VAEntrypointVLD)
		return VA_STATUS_ERROR_UNSUPPORTED_ENTRYPOINT;
	for (i = 0; i < num; i++)
		attribs[i].value = config_attrib(profile, attribs[i].type);
	return VA_STATUS_SUCCESS;
}

static VAStatus va_CreateConfig(VADriverContextP ctx, VAProfile profile, VAEntrypoint entrypoint,
				VAConfigAttrib *attribs, int num, VAConfigID *id)
{
	struct driver *d = drv(ctx);
	VAStatus st = VA_STATUS_ERROR_MAX_NUM_EXCEEDED;
	int i;

	if (!profile_fourcc(profile))
		return VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
	if (entrypoint != VAEntrypointVLD)
		return VA_STATUS_ERROR_UNSUPPORTED_ENTRYPOINT;
	for (i = 0; i < num; i++)
		if (attribs[i].type == VAConfigAttribRTFormat &&
		    !(attribs[i].value & config_attrib(profile, VAConfigAttribRTFormat)))
			return VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT;
	pthread_mutex_lock(&d->lock);
	for (i = 0; i < N_CONFIG; i++) {
		if (d->configs[i].used)
			continue;
		d->configs[i].used = true;
		d->configs[i].profile = profile;
		d->configs[i].seq = ++d->config_seq;
		*id = ID_CONFIG + i;
		st = VA_STATUS_SUCCESS;
		break;
	}
	pthread_mutex_unlock(&d->lock);
	return st;
}

static VAStatus va_DestroyConfig(VADriverContextP ctx, VAConfigID id)
{
	struct driver *d = drv(ctx);
	struct config *c;

	pthread_mutex_lock(&d->lock);
	c = get_config(d, id);
	if (c)
		c->used = false;
	pthread_mutex_unlock(&d->lock);
	return c ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_INVALID_CONFIG;
}

static VAStatus va_QueryConfigAttributes(VADriverContextP ctx, VAConfigID id, VAProfile *profile,
					 VAEntrypoint *entrypoint, VAConfigAttrib *attribs, int *num)
{
	static const VAConfigAttribType types[] = {
		VAConfigAttribRTFormat, VAConfigAttribMaxPictureWidth, VAConfigAttribMaxPictureHeight,
		VAConfigAttribDecSliceMode,
	};
	struct driver *d = drv(ctx);
	struct config *c;
	unsigned int i;

	pthread_mutex_lock(&d->lock);
	c = get_config(d, id);
	if (c)
		*profile = c->profile;
	pthread_mutex_unlock(&d->lock);
	if (!c)
		return VA_STATUS_ERROR_INVALID_CONFIG;
	*entrypoint = VAEntrypointVLD;
	for (i = 0; i < sizeof(types) / sizeof(types[0]); i++) {
		attribs[i].type = types[i];
		attribs[i].value = config_attrib(*profile, types[i]);
	}
	*num = i;
	return VA_STATUS_SUCCESS;
}

static VAStatus va_QuerySurfaceAttributes(VADriverContextP ctx, VAConfigID config, VASurfaceAttrib *attribs,
					  unsigned int *num)
{
	static const struct {
		VASurfaceAttribType type;
		unsigned int flags;
		int value;
	} list[] = {
		{ VASurfaceAttribPixelFormat, VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE,
		  VA_FOURCC_NV12 },	/* the first one: only for a profile with 8 bits */
		{ VASurfaceAttribMinWidth, VA_SURFACE_ATTRIB_GETTABLE, MIN_W },
		{ VASurfaceAttribMinHeight, VA_SURFACE_ATTRIB_GETTABLE, MIN_H },
		{ VASurfaceAttribMaxWidth, VA_SURFACE_ATTRIB_GETTABLE, MAX_W },
		{ VASurfaceAttribMaxHeight, VA_SURFACE_ATTRIB_GETTABLE, MAX_H },
		{ VASurfaceAttribMemoryType, VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE,
		  VA_SURFACE_ATTRIB_MEM_TYPE_VA },
		{ VASurfaceAttribPixelFormat, VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE,
		  VA_FOURCC_P010 },	/* the last one: only for a profile with 10 bits */
	};
	struct driver *d = drv(ctx);
	unsigned int i, n = sizeof(list) / sizeof(list[0]), first, formats;
	struct config *c;

	pthread_mutex_lock(&d->lock);
	c = get_config(d, config);
	formats = c ? profile_formats(c->profile) : VA_RT_FORMAT_YUV420;
	pthread_mutex_unlock(&d->lock);
	if (!(formats & VA_RT_FORMAT_YUV420_10))
		n--;
	first = !(formats & VA_RT_FORMAT_YUV420);
	n -= first;
	if (!attribs) {
		*num = n;
		return VA_STATUS_SUCCESS;
	}
	if (*num < n) {
		*num = n;
		return VA_STATUS_ERROR_MAX_NUM_EXCEEDED;
	}
	for (i = 0; i < n; i++) {
		attribs[i].type = list[first + i].type;
		attribs[i].flags = list[first + i].flags;
		attribs[i].value.type = VAGenericValueTypeInteger;
		attribs[i].value.value.i = list[first + i].value;
	}
	*num = n;
	return VA_STATUS_SUCCESS;
}

/* VA-API: surfaces */

static VAStatus va_CreateSurfaces2(VADriverContextP ctx, unsigned int format, unsigned int width,
				   unsigned int height, VASurfaceID *ids, unsigned int num,
				   VASurfaceAttrib *attribs, unsigned int num_attribs)
{
	const VASurfaceAttribExternalBuffers *ext = NULL;
	struct driver *d = drv(ctx);
	unsigned int i, k, made = 0;
	bool prime = false, ten = format == VA_RT_FORMAT_YUV420_10;

	if (format != VA_RT_FORMAT_YUV420 && !ten)
		return VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT;
	if (!width || !height || width > MAX_W || height > MAX_H)
		return VA_STATUS_ERROR_RESOLUTION_NOT_SUPPORTED;
	for (i = 0; i < num_attribs; i++) {
		if (!(attribs[i].flags & VA_SURFACE_ATTRIB_SETTABLE))
			continue;
		if (attribs[i].type == VASurfaceAttribPixelFormat &&
		    attribs[i].value.value.i != (int)(ten ? VA_FOURCC_P010 : VA_FOURCC_NV12))
			return VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT;
		if (attribs[i].type == VASurfaceAttribMemoryType) {
			prime = attribs[i].value.value.i == VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME;
			if (!prime && attribs[i].value.value.i != VA_SURFACE_ATTRIB_MEM_TYPE_VA)
				return VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE;
		}
		if (attribs[i].type == VASurfaceAttribExternalBufferDescriptor)
			ext = attribs[i].value.value.p;
	}
	if (prime != !!ext || (prime && num != 1))
		return VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE;
	pthread_mutex_lock(&d->lock);
	for (k = 0; k < N_SURFACE && made < num; k++) {
		struct surface *s = &d->surfaces[k];

		if (s->used)
			continue;
		memset(s, 0, sizeof(*s));
		s->used = true;
		s->width = width;
		s->height = height;
		s->ten = ten;
		s->ctx = -1;
		s->cap = -1;
		s->fd = -1;
		if (ext && surface_import(d, s, ext) < 0) {
			dbg("memory that did not come from a surface of this driver");
			s->used = false;
			pthread_mutex_unlock(&d->lock);
			return VA_STATUS_ERROR_INVALID_PARAMETER;
		}
		ids[made++] = ID_SURFACE + k;
	}
	if (made < num) {
		for (i = 0; i < made; i++)
			d->surfaces[ids[i] - ID_SURFACE].used = false;
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_MAX_NUM_EXCEEDED;
	}
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

static VAStatus va_CreateSurfaces(VADriverContextP ctx, int width, int height, int format, int num,
				  VASurfaceID *ids)
{
	return va_CreateSurfaces2(ctx, format, width, height, ids, num, NULL, 0);
}

static VAStatus va_DestroySurfaces(VADriverContextP ctx, VASurfaceID *ids, int num)
{
	struct driver *d = drv(ctx);
	VAStatus st = VA_STATUS_SUCCESS;
	int i;

	pthread_mutex_lock(&d->lock);
	for (i = 0; i < num; i++) {
		struct surface *s = get_surface(d, ids[i]);

		if (!s) {
			st = VA_STATUS_ERROR_INVALID_SURFACE;
			continue;
		}
		surface_release(d, s);
		if (s->own)
			close(s->fd);
		s->own = 0;
		s->used = false;
	}
	pthread_mutex_unlock(&d->lock);
	return st;
}

static VAStatus va_SyncSurface2(VADriverContextP ctx, VASurfaceID id, uint64_t timeout_ns)
{
	struct driver *d = drv(ctx);
	struct surface *s;
	VAStatus st = VA_STATUS_ERROR_INVALID_SURFACE;

	pthread_mutex_lock(&d->lock);
	s = get_surface(d, id);
	if (s)
		st = surface_wait(d, s, timeout_ns == VA_TIMEOUT_INFINITE ? EXPORT_WAIT_MS :
				  timeout_ns / 1000000);
	pthread_mutex_unlock(&d->lock);
	return st;
}

static VAStatus va_SyncSurface(VADriverContextP ctx, VASurfaceID id)
{
	return va_SyncSurface2(ctx, id, VA_TIMEOUT_INFINITE);
}

static VAStatus va_QuerySurfaceStatus(VADriverContextP ctx, VASurfaceID id, VASurfaceStatus *status)
{
	struct driver *d = drv(ctx);
	struct surface *s;

	pthread_mutex_lock(&d->lock);
	s = get_surface(d, id);
	if (s) {
		surface_wait(d, s, 0);
		*status = s->state == S_PENDING ? VASurfaceRendering : VASurfaceReady;
	}
	pthread_mutex_unlock(&d->lock);
	return s ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_INVALID_SURFACE;
}

static VAStatus va_ExportSurfaceHandle(VADriverContextP ctx, VASurfaceID id, uint32_t mem_type, uint32_t flags,
				       void *descriptor)
{
	struct driver *d = drv(ctx);
	VADRMPRIMESurfaceDescriptor *p = descriptor;
	struct surface *s;
	VAStatus st;
	int fd;

	if (mem_type != VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2)
		return VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE;
	pthread_mutex_lock(&d->lock);
	s = get_surface(d, id);
	if (!s) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_SURFACE;
	}
	/* The application asks for the frame before it waits for it, or for the memory before there is a frame */
	st = surface_wait(d, s, EXPORT_WAIT_MS);
	if (st == VA_STATUS_SUCCESS && !s->touched && !s->own && surface_own(ctx, d, s) < 0)
		st = VA_STATUS_ERROR_ALLOCATION_FAILED;
	if (st == VA_STATUS_SUCCESS && !s->own && s->state != S_READY)
		st = VA_STATUS_ERROR_INVALID_SURFACE;	/* nothing was decoded into it */
	if (st != VA_STATUS_SUCCESS) {
		dbg("export of surface %#x: state %d, status %#x", id, s->state, st);
		pthread_mutex_unlock(&d->lock);
		return st;
	}
	fd = fcntl(s->fd, F_DUPFD_CLOEXEC, 0);
	if (fd < 0) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_ALLOCATION_FAILED;
	}
	memset(p, 0, sizeof(*p));
	p->fourcc = s->ten ? VA_FOURCC_P010 : VA_FOURCC_NV12;
	p->width = s->width;
	p->height = s->height;
	p->num_objects = 1;
	p->objects[0].fd = fd;
	p->objects[0].size = s->size;
	p->objects[0].drm_format_modifier = DRM_FORMAT_MOD_LINEAR;
	if (flags & VA_EXPORT_SURFACE_COMPOSED_LAYERS) {
		p->num_layers = 1;
		p->layers[0].drm_format = s->ten ? DRM_FORMAT_P010 : DRM_FORMAT_NV12;
		p->layers[0].num_planes = 2;
		p->layers[0].pitch[0] = s->stride;
		p->layers[0].offset[1] = s->stride * s->lines;
		p->layers[0].pitch[1] = s->stride;
	} else {
		p->num_layers = 2;
		p->layers[0].drm_format = s->ten ? DRM_FORMAT_R16 : DRM_FORMAT_R8;
		p->layers[0].num_planes = 1;
		p->layers[0].pitch[0] = s->stride;
		p->layers[1].drm_format = s->ten ? DRM_FORMAT_GR1616 : DRM_FORMAT_GR88;
		p->layers[1].num_planes = 1;
		p->layers[1].offset[0] = s->stride * s->lines;
		p->layers[1].pitch[0] = s->stride;
	}
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

/* VA-API: contexts and pictures */

static VAStatus va_CreateContext(VADriverContextP ctx, VAConfigID config, int width, int height, int flag,
				 VASurfaceID *targets, int num_targets, VAContextID *id)
{
	struct driver *d = drv(ctx);
	VAStatus st = VA_STATUS_ERROR_MAX_NUM_EXCEEDED;
	struct config *cfg;
	int i, k;

	(void)flag;
	if (width < MIN_W || height < MIN_H || width > MAX_W || height > MAX_H)
		return VA_STATUS_ERROR_RESOLUTION_NOT_SUPPORTED;
	pthread_mutex_lock(&d->lock);
	cfg = get_config(d, config);
	if (!cfg) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_CONFIG;
	}
	for (i = 0; i < N_CONTEXT; i++) {
		struct context *c = &d->contexts[i];

		if (c->used)
			continue;
		memset(c, 0, sizeof(*c));
		c->profile = cfg->profile;
		c->fourcc = profile_fourcc(cfg->profile);
		c->width = width;
		c->height = height;
		c->target = c->first = -1;
		st = make_room(d, c) ? context_open(d, c) : VA_STATUS_ERROR_HW_BUSY;
		if (st == VA_STATUS_ERROR_HW_BUSY &&
		    (c->fourcc == V4L2_PIX_FMT_HEVC || now_ms() < d->ended + CHANGE_MS) && context_soft(d, c))
			st = VA_STATUS_SUCCESS;
		if (st != VA_STATUS_SUCCESS)
			break;
		c->used = true;
		c->last_use = now_ms();
		c->gen = ++d->gen;
		for (k = 0; targets && k < num_targets; k++) {
			struct surface *s = get_surface(d, targets[k]);

			if (s)
				s->fourcc = c->fourcc;
		}
		*id = ID_CONTEXT + i;
		if (c->fd >= 0)
			idle_watch(d);
		dbg("context %d: %dx%d, profile %d", i, width, height, cfg->profile);
		break;
	}
	pthread_mutex_unlock(&d->lock);
	return st;
}

static VAStatus va_DestroyContext(VADriverContextP ctx, VAContextID id)
{
	struct driver *d = drv(ctx);
	struct context *c;

	pthread_mutex_lock(&d->lock);
	c = get_context(d, id);
	if (c) {
		if (c->seq)
			d->ended = now_ms();
		context_close(d, c);
	}
	pthread_mutex_unlock(&d->lock);
	return c ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_INVALID_CONTEXT;
}

static VAStatus va_CreateBuffer(VADriverContextP ctx, VAContextID context, VABufferType type, unsigned int size,
				unsigned int count, void *data, VABufferID *id)
{
	struct driver *d = drv(ctx);
	VAStatus st = VA_STATUS_ERROR_MAX_NUM_EXCEEDED;
	void *mem;
	int i;

	(void)context;
	if (!size || !count || (uint64_t)size * count > (64u << 20))
		return VA_STATUS_ERROR_INVALID_PARAMETER;
	mem = malloc((size_t)size * count);
	if (!mem)
		return VA_STATUS_ERROR_ALLOCATION_FAILED;
	if (data)
		memcpy(mem, data, (size_t)size * count);
	else
		memset(mem, 0, (size_t)size * count);
	pthread_mutex_lock(&d->lock);
	for (i = 0; i < N_BUFFER; i++) {
		struct buffer *b = &d->buffers[i];

		if (b->used)
			continue;
		b->used = true;
		b->type = type;
		b->size = size;
		b->count = count;
		b->data = mem;
		*id = ID_BUFFER + i;
		st = VA_STATUS_SUCCESS;
		break;
	}
	pthread_mutex_unlock(&d->lock);
	if (st != VA_STATUS_SUCCESS)
		free(mem);
	return st;
}

static VAStatus va_BufferSetNumElements(VADriverContextP ctx, VABufferID id, unsigned int count)
{
	struct driver *d = drv(ctx);
	VAStatus st = VA_STATUS_ERROR_INVALID_BUFFER;
	struct buffer *b;

	pthread_mutex_lock(&d->lock);
	b = get_buffer(d, id);
	if (b && count && count <= b->count) {
		b->count = count;
		st = VA_STATUS_SUCCESS;
	} else if (b) {
		st = VA_STATUS_ERROR_INVALID_PARAMETER;
	}
	pthread_mutex_unlock(&d->lock);
	return st;
}

static VAStatus va_MapBuffer(VADriverContextP ctx, VABufferID id, void **data)
{
	struct driver *d = drv(ctx);
	struct buffer *b;

	pthread_mutex_lock(&d->lock);
	b = get_buffer(d, id);
	if (b)
		*data = b->data;
	pthread_mutex_unlock(&d->lock);
	return b ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_INVALID_BUFFER;
}

#if VA_CHECK_VERSION(1, 21, 0)
static VAStatus va_MapBuffer2(VADriverContextP ctx, VABufferID id, void **data, uint32_t flags)
{
	(void)flags;
	return va_MapBuffer(ctx, id, data);
}
#endif

static VAStatus va_UnmapBuffer(VADriverContextP ctx, VABufferID id)
{
	struct driver *d = drv(ctx);
	struct buffer *b;

	pthread_mutex_lock(&d->lock);
	b = get_buffer(d, id);
	pthread_mutex_unlock(&d->lock);
	return b ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_INVALID_BUFFER;
}

static VAStatus va_DestroyBuffer(VADriverContextP ctx, VABufferID id)
{
	struct driver *d = drv(ctx);
	struct buffer *b;

	pthread_mutex_lock(&d->lock);
	b = get_buffer(d, id);
	if (b) {
		free(b->data);
		memset(b, 0, sizeof(*b));
	}
	pthread_mutex_unlock(&d->lock);
	return b ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_INVALID_BUFFER;
}

static VAStatus va_BufferInfo(VADriverContextP ctx, VABufferID id, VABufferType *type, unsigned int *size,
			      unsigned int *count)
{
	struct driver *d = drv(ctx);
	struct buffer *b;

	pthread_mutex_lock(&d->lock);
	b = get_buffer(d, id);
	if (b) {
		*type = b->type;
		*size = b->size;
		*count = b->count;
	}
	pthread_mutex_unlock(&d->lock);
	return b ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_INVALID_BUFFER;
}

static VAStatus va_BeginPicture(VADriverContextP ctx, VAContextID context, VASurfaceID target)
{
	struct driver *d = drv(ctx);
	struct context *c;
	struct surface *s;
	VAStatus st = VA_STATUS_SUCCESS;

	pthread_mutex_lock(&d->lock);
	c = get_context(d, context);
	s = get_surface(d, target);
	if (!c) {
		st = VA_STATUS_ERROR_INVALID_CONTEXT;
	} else if (!s) {
		st = VA_STATUS_ERROR_INVALID_SURFACE;
	} else {
		/* Whatever the surface held is no longer wanted */
		surface_release(d, s);
		s->touched = true;
		s->ctx = c - d->contexts;
		s->ctx_gen = c->gen;
		s->av1_id = 0;
		c->target = s - d->surfaces;
		c->au_len = 0;
		c->have_pic = c->have_iq = c->have_loose = false;
		c->nslices = c->slices_filled = 0;
	}
	pthread_mutex_unlock(&d->lock);
	return st;
}

/*
 * The parameters of the slices of H.264 or HEVC, or of the tiles of AV1. They
 * come before their bytes, or behind them (AV1 in Chromium).
 */
static VAStatus take_slice_params(struct context *c, const struct buffer *b)
{
	bool h264 = c->fourcc == V4L2_PIX_FMT_H264, av1 = c->fourcc == V4L2_PIX_FMT_AV1;
	unsigned int i;

	if (b->size < (h264 ? sizeof(VASliceParameterBufferH264) :
		       av1 ? sizeof(VASliceParameterBufferAV1) : sizeof(VASliceParameterBufferHEVC)) ||
	    b->count > (unsigned int)(MAX_SLICES - c->nslices))
		return VA_STATUS_ERROR_INVALID_PARAMETER;
	if (c->nslices + (int)b->count > c->slices_cap) {
		int cap = (c->nslices + b->count) * 2;
		struct slice *p = realloc(c->slices, cap * sizeof(*p));

		if (!p)
			return VA_STATUS_ERROR_ALLOCATION_FAILED;
		c->slices = p;
		c->slices_cap = cap;
	}
	for (i = 0; i < b->count; i++) {
		const uint8_t *data = (const uint8_t *)b->data + (size_t)i * b->size;
		struct slice *s = &c->slices[c->nslices];
		VASliceParameterBufferBase base;

		memcpy(&base, data, sizeof(base));
		if (base.slice_data_flag != VA_SLICE_DATA_FLAG_ALL)
			return VA_STATUS_ERROR_INVALID_PARAMETER;
		s->offset = base.slice_data_offset;
		s->len = base.slice_data_size;
		if (h264)
			memcpy(&s->h264, data, sizeof(s->h264));
		if (av1) {
			VASliceParameterBufferAV1 tile;

			memcpy(&tile, data, sizeof(tile));
			s->row = tile.tile_row;
			s->col = tile.tile_column;
		}
		if (c->have_loose) {
			if (s->offset > c->loose_len || s->len > c->loose_len - s->offset)
				return VA_STATUS_ERROR_INVALID_PARAMETER;
			s->offset += c->loose;
			c->slices_filled++;
		}
		c->nslices++;
	}
	return VA_STATUS_SUCCESS;
}

/* The bytes of the slices whose parameters came since the last ones */
static VAStatus take_slice_data(struct context *c, size_t len)
{
	size_t start = c->au_len;
	int i;

	c->have_loose = c->slices_filled == c->nslices;
	if (c->have_loose) {
		c->loose = start;
		c->loose_len = len;
		return VA_STATUS_SUCCESS;
	}
	for (i = c->slices_filled; i < c->nslices; i++) {
		struct slice *s = &c->slices[i];

		if (s->offset > len || s->len > len - s->offset)
			return VA_STATUS_ERROR_INVALID_PARAMETER;
		s->offset += start;
	}
	c->slices_filled = c->nslices;
	return VA_STATUS_SUCCESS;
}

static VAStatus take_buffer(struct context *c, const struct buffer *b)
{
	bool vp9 = c->fourcc == V4L2_PIX_FMT_VP9, h264 = c->fourcc == V4L2_PIX_FMT_H264;
	bool av1 = c->fourcc == V4L2_PIX_FMT_AV1;
	size_t len = (size_t)b->size * b->count, want;
	VAStatus st;

	switch (b->type) {
	case VAPictureParameterBufferType:
		if (vp9)
			return VA_STATUS_SUCCESS;
		want = h264 ? sizeof(c->pic.h264) : av1 ? sizeof(c->pic.av1) : sizeof(c->pic.hevc);
		if (len < want)
			return VA_STATUS_ERROR_INVALID_PARAMETER;
		memcpy(&c->pic, b->data, want);
		c->have_pic = true;
		return VA_STATUS_SUCCESS;
	case VAIQMatrixBufferType:
		if (vp9 || av1)
			return VA_STATUS_SUCCESS;
		if (len < (h264 ? sizeof(c->iq.h264) : sizeof(c->iq.hevc)))
			return VA_STATUS_ERROR_INVALID_PARAMETER;
		memcpy(&c->iq, b->data, h264 ? sizeof(c->iq.h264) : sizeof(c->iq.hevc));
		c->have_iq = true;
		return VA_STATUS_SUCCESS;
	case VASliceParameterBufferType:
		return vp9 ? VA_STATUS_SUCCESS : take_slice_params(c, b);
	case VASliceDataBufferType:
		/* First the room: the slices must not name bytes that did not come */
		if (!grow(&c->au, &c->au_cap, c->au_len + len))
			return VA_STATUS_ERROR_ALLOCATION_FAILED;
		st = vp9 ? VA_STATUS_SUCCESS : take_slice_data(c, len);
		if (st != VA_STATUS_SUCCESS)
			return st;
		memcpy(c->au + c->au_len, b->data, len);
		c->au_len += len;
		return VA_STATUS_SUCCESS;
	default:
		return VA_STATUS_SUCCESS;
	}
}

static VAStatus va_RenderPicture(VADriverContextP ctx, VAContextID context, VABufferID *ids, int num)
{
	struct driver *d = drv(ctx);
	VAStatus st = VA_STATUS_SUCCESS;
	struct context *c;
	int i;

	pthread_mutex_lock(&d->lock);
	c = get_context(d, context);
	if (!c || c->target < 0)
		st = VA_STATUS_ERROR_INVALID_CONTEXT;
	for (i = 0; st == VA_STATUS_SUCCESS && i < num; i++) {
		struct buffer *b = get_buffer(d, ids[i]);

		st = b ? take_buffer(c, b) : VA_STATUS_ERROR_INVALID_BUFFER;
	}
	if (st != VA_STATUS_SUCCESS && c)
		c->have_pic = false;	/* a part is missing: nothing for the decoder */
	pthread_mutex_unlock(&d->lock);
	return st;
}

static bool vp9_picture(struct context *c, const struct surface *s, struct picture *p)
{
	struct vp9_head h;

	/* Profile 0 has 8 bits. Profile 2 has 10 or 12 */
	if (vp9_parse(c->au, c->au_len, &h) < 0 || h.show_existing || h.profile != (s->ten ? 2 : 0) || h.twelve) {
		dbg("a picture of %zu bytes that is not a VP9 frame of %d bits", c->au_len, s->ten ? 10 : 8);
		return false;
	}
	p->data = c->au;
	p->len = c->au_len;
	p->start = h.key;
	p->shown = h.show || h.refresh;
	if (!h.show && h.refresh)
		p->again = 0x88 | __builtin_ctz(h.refresh);
	return true;
}

static unsigned int reorder_depth(void)
{
	const char *e = getenv("MT6897_VA_REORDER");

	return e ? strtoul(e, NULL, 10) : 0;
}

/* The bytes of a slice without a start code, which some applications send along */
static const uint8_t *slice_nal(const struct context *c, const struct slice *s, size_t *len)
{
	const uint8_t *p = c->au + s->offset;
	size_t zeros = 0;

	*len = s->len;
	while (zeros < s->len && !p[zeros])
		zeros++;
	if (zeros >= 2 && zeros < s->len && p[zeros] == 1) {
		*len -= zeros + 1;
		p += zeros + 1;
	}
	return p;
}

/*
 * An H.264 or HEVC picture: its slices with start codes, behind the parameter
 * sets. The decoder gets the sequence parameter set with every picture the
 * stream can begin with, and the one of the picture whenever it is another.
 */
static bool nal_picture(struct context *c, const struct surface *s, struct picture *p)
{
	bool h264 = c->fourcc == V4L2_PIX_FMT_H264, intra = true, idr = false, refs = false;
	unsigned int pps_id = 0, l0 = c->l0_default, l1 = c->l1_default, w, h;
	size_t slices = 0, total = 0, n, sps_len, pps_len;
	uint8_t sps[PS_MAX], pps[PS_MAX];
	const char *why = "a picture with a part missing";
	bool l0_known = false, l1_known = false;
	int type = 0, i;

	if (!c->have_pic || !c->nslices || c->slices_filled != c->nslices)
		goto refuse;
	/* Slices may share bytes: the sum can be more than what the application sent */
	why = "slices that do not fit in a stream buffer";
	for (i = 0; i < c->nslices; i++) {
		total += c->slices[i].len;
		if (total > c->out_len)
			goto refuse;
	}
	total += (size_t)c->nslices * PS_SLICE_GROW;
	if (!grow(&c->es, &c->es_cap, 2 * PS_MAX + total)) {
		p->st = VA_STATUS_ERROR_ALLOCATION_FAILED;
		return false;
	}
	/* The slices first: they say what the parameter sets need */
	for (i = 0; i < c->nslices; i++) {
		const uint8_t *nal = slice_nal(c, &c->slices[i], &n);
		uint8_t *out = c->es + 2 * PS_MAX + slices;
		unsigned int id;
		bool idr_slice;

		if (h264) {
			struct ps_h264_slice s;

			if (!ps_h264_slice(&c->pic.h264, &c->slices[i].h264, nal, n, &s, &why))
				goto refuse;
			why = "H.264 slices that do not belong together";
			if ((l0_known && s.l0_default >= 0 && l0 != (unsigned int)s.l0_default) ||
			    (l1_known && s.l1_default >= 0 && l1 != (unsigned int)s.l1_default))
				goto refuse;
			if (s.l0_default >= 0) {
				l0 = s.l0_default;
				l0_known = true;
			}
			if (s.l1_default >= 0) {
				l1 = s.l1_default;
				l1_known = true;
			}
			id = s.pps_id;
			idr_slice = s.idr;
			intra &= s.intra;
			p->shown = true;
			memcpy(out, "\0\0\0\1", 4);
			memcpy(out + 4, nal, n);
			n += 4;
		} else {
			struct ps_hevc_slice s;

			if (!i)
				type = nal[0] >> 1 & 63;
			n = ps_hevc_slice(&c->pic.hevc, nal, n, &s, out, total - slices, &why);
			if (!n)
				goto refuse;
			id = s.pps_id;
			idr_slice = s.idr;
			intra &= s.irap;
			if (!i)
				p->shown = s.output;
		}
		why = "one picture with two picture parameter sets";
		if (i && (id != pps_id || idr_slice != idr))
			goto refuse;
		pps_id = id;
		idr = idr_slice;
		slices += n;
	}
	/* Without references of its own, nothing after the picture can have older ones either */
	for (i = 0; i < 16; i++)
		refs |= h264 ? !(c->pic.h264.ReferenceFrames[i].flags & VA_PICTURE_H264_INVALID) :
			i < 15 && !(c->pic.hevc.ReferenceFrames[i].flags & VA_PICTURE_HEVC_INVALID);
	p->start = idr || (intra && !refs);
	p->leading = type >= 6 && type <= 9;	/* RADL and RASL */

	if (h264) {
		const VAIQMatrixBufferH264 *iq = c->have_iq ? &c->iq.h264 : NULL;

		w = (c->pic.h264.picture_width_in_mbs_minus1 + 1) * 16;
		h = (c->pic.h264.picture_height_in_mbs_minus1 + 1) * 16;
		sps_len = ps_h264_sps(&c->pic.h264, c->profile, iq, reorder_depth(), sps, sizeof(sps), &why);
		pps_len = ps_h264_pps(&c->pic.h264, iq, pps_id, l0, l1, pps, sizeof(pps), &why);
	} else {
		w = c->pic.hevc.pic_width_in_luma_samples;
		h = c->pic.hevc.pic_height_in_luma_samples;
		sps_len = ps_hevc_vps_sps(&c->pic.hevc, reorder_depth(), sps, sizeof(sps), &why);
		pps_len = ps_hevc_pps(&c->pic.hevc, c->have_iq ? &c->iq.hevc : NULL, pps_id, pps,
				      sizeof(pps), &why);
	}
	if (!sps_len || !pps_len)
		goto refuse;
	why = "a picture and a surface with different bit depths";
	if (!h264 && s->ten != !!c->pic.hevc.bit_depth_luma_minus8)
		goto refuse;
	/* The frame buffers are made for the size of the context */
	why = "a picture larger than its context";
	if (w > ((unsigned int)c->width + 63) / 64 * 64 || h > ((unsigned int)c->height + 63) / 64 * 64)
		goto refuse;
	why = "another sequence in the middle of one";
	p->other = c->sps_len && (sps_len != c->sps_len || memcmp(sps, c->sps, sps_len));
	if (p->other && !p->start)
		goto refuse;

	/* The parameter sets go right in front of the slices, which are already in place */
	n = 0;
	if (p->start) {
		c->pps_len = 0;
		n = sps_len;
	} else if (c->history.point && !p->leading) {
		c->pps_len = 0;		/* history_point() may drop the picture that had it */
	}
	if (pps_len != c->pps_len || memcmp(pps, c->pps, pps_len))
		n += pps_len;
	p->data = c->es + 2 * PS_MAX - n;
	p->len = n + slices;
	if (p->start)
		memcpy(c->es + 2 * PS_MAX - n, sps, sps_len);
	if (n > (p->start ? sps_len : 0))
		memcpy(c->es + 2 * PS_MAX - pps_len, pps, pps_len);
	if (type == 21 && !p->start) {
		p->cra_len = sps_len + pps_len + slices;
		p->cra = c->es + 2 * PS_MAX - pps_len - sps_len;
		memcpy(c->es + 2 * PS_MAX - pps_len - sps_len, sps, sps_len);
		memcpy(c->es + 2 * PS_MAX - pps_len, pps, pps_len);
	}
	memcpy(c->sps, sps, sps_len);
	memcpy(c->pps, pps, pps_len);
	c->sps_len = sps_len;
	c->pps_len = pps_len;
	c->l0_default = l0;
	c->l1_default = l1;
	return true;
refuse:
	dbg("refused: %s", why);
	p->st = VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
	return false;
}

/* The tiles of a picture in their order, each but the last behind its size */
static bool av1_tiles(struct context *c, const char **why)
{
	unsigned int cols = c->pic.av1.tile_cols, n = cols * c->pic.av1.tile_rows, k;
	struct av1_pic *a = &c->av1;
	size_t total = 0;
	int i;

	*why = "a picture with a part missing";
	if (!c->have_pic || !n || c->nslices != (int)n || c->slices_filled != c->nslices)
		return false;
	for (i = 0; i < c->nslices; i++) {
		if (!c->slices[i].len)
			return false;
		total += c->slices[i].len + AV1_TILE_SIZE;
		if (total > c->out_len) {
			*why = "tiles that do not fit in a stream buffer";
			return false;
		}
	}
	if (!grow(&a->tiles, &a->cap, total)) {
		*why = "no memory";
		return false;
	}
	a->len = 0;
	for (k = 0; k < n; k++) {
		const struct slice *s = &c->slices[k];

		if (s->row != k / cols || s->col != k % cols) {
			*why = "tiles that are not in their order";
			return false;
		}
		for (i = 0; i < AV1_TILE_SIZE && k + 1 < n; i++)
			a->tiles[a->len++] = (s->len - 1) >> (8 * i);
		memcpy(a->tiles + a->len, c->au + s->offset, s->len);
		a->len += s->len;
	}
	return true;
}

/*
 * An AV1 picture. First comes what its reference map says about the picture
 * before it, then a slot for the picture itself (see mt6897_av1.c).
 */
static bool av1_picture(struct driver *d, struct context *c, struct picture *p)
{
	struct surface *ref, *out;
	struct av1_pic *a = &c->av1, swap;
	uint8_t seq[AV1_HEAD_MAX];
	unsigned int refresh;
	size_t seq_len, len;
	const char *why;
	uint64_t id;
	int i;

	if (!av1_tiles(c, &why))
		goto refuse;
	a->va = c->pic.av1;
	why = "a picture without a surface";
	ref = get_surface(d, a->va.current_frame);
	out = a->va.film_grain_info.film_grain_info_fields.bits.apply_grain ?
	      get_surface(d, a->va.current_display_picture) : ref;
	if (!ref || !out)
		goto refuse;
	why = "a picture and a surface with different bit depths";
	if (out->ten != !!a->va.bit_depth_idx || ref->ten != out->ten)
		goto refuse;
	p->s = out;
	if (out != ref) {
		surface_release(d, out);
		out->touched = true;
	}
	ref->av1_id = out->av1_id = 0;
	for (i = 0; i < AV1_SLOTS; i++) {
		struct surface *s = get_surface(d, a->va.ref_frame_map[i]);

		/* A shown key frame ends all references, and its map says nothing */
		a->map[i] = s && !(a->va.pic_info_fields.bits.show_frame && !a->va.pic_info_fields.bits.frame_type) ?
			    s->av1_id : 0;
	}
	p->start = av1_starts(a);
	p->shown = true;
	if (!c->capturing && !p->start)
		return true;		/* it is going to be dropped */
	seq_len = av1_sequence(&a->va, seq, sizeof(seq), &why);
	if (!seq_len)
		goto refuse;
	why = "a picture larger than its context";
	if (a->va.frame_width_minus1 >= (c->width + 63) / 64 * 64 ||
	    a->va.frame_height_minus1 >= (c->height + 63) / 64 * 64)
		goto refuse;
	p->other = c->sps_len && (seq_len != c->sps_len || memcmp(seq, c->sps, seq_len));
	why = "another sequence or size in the middle of one";
	if (p->other && !p->start)
		goto refuse;

	/* The picture before this one */
	refresh = av1_kept(&c->last, a, c->slots);
	if (c->last_state == L_HELD) {
		av1_send_held(d, c, refresh, L_NONE);
	} else if (c->last_state == L_UNKEPT && refresh) {
		if (!grow(&c->again, &c->again_cap, AV1_HEAD_MAX + 16 + c->last.len)) {
			p->st = VA_STATUS_ERROR_ALLOCATION_FAILED;
			return false;
		}
		c->again_len = av1_frame(&c->last, c->slots, refresh, false, c->again, c->again_cap, &why);
		if (!c->again_len)
			goto refuse;
		av1_store(&c->last, c->slots, refresh);
		c->num_again++;
	}
	c->last_state = L_NONE;
	c->num_pics++;
	if (c->failed)
		return false;

	a->id = id = ++c->seq;
	if (p->start) {
		memcpy(c->sps, seq, seq_len);
		c->sps_len = seq_len;
		c->again_len = 0;
	}
	refresh = av1_room(a, c->slots);
	if (refresh) {
		len = av1_unit(c, a, refresh, &why);
		if (!len)
			goto refuse;
		p->data = c->es;
		p->len = len;
	} else {
		/* Look at the headers now: later there is nobody to tell */
		len = AV1_HEAD_MAX + 16 + a->len;
		if (!grow(&c->es, &c->es_cap, len) ||
		    !av1_frame(a, c->slots, 0, true, c->es, c->es_cap, &why))
			goto refuse;
		swap = c->last;
		c->last = c->av1;
		c->av1 = swap;
		p->hold = true;
		c->num_held++;
	}
	ref->av1_id = id;
	return true;
refuse:
	dbg("refused: %s", why);
	p->st = VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
	return false;
}

/* Whether the picture that was put together surely needs nothing from before. "No" costs only time */
static bool picture_starts(const struct context *c)
{
	const VADecPictureParameterBufferAV1 *av1 = &c->pic.av1;
	struct vp9_head h;
	const uint8_t *nal;
	size_t len;

	if (c->fourcc == V4L2_PIX_FMT_VP9)
		return !vp9_parse(c->au, c->au_len, &h) && !h.show_existing && h.key;
	if (!c->have_pic || !c->nslices || c->slices_filled != c->nslices)
		return false;
	if (c->fourcc == V4L2_PIX_FMT_AV1)
		return !av1->pic_info_fields.bits.frame_type && av1->pic_info_fields.bits.show_frame;
	nal = slice_nal(c, &c->slices[0], &len);
	if (!len)
		return false;
	return c->fourcc == V4L2_PIX_FMT_H264 ? (nal[0] & 31) == 5 : (nal[0] >> 1 & 63) == 19 || (nal[0] >> 1 & 63) == 20;
}

static VAStatus va_EndPicture(VADriverContextP ctx, VAContextID context)
{
	struct driver *d = drv(ctx);
	VAStatus st = VA_STATUS_ERROR_DECODING_ERROR;
	struct picture p = { .st = VA_STATUS_ERROR_DECODING_ERROR };
	struct context *c;
	struct surface *s;
	uint64_t cookie;
	unsigned int gen;
	int ci;
	bool vp9, ok, again;

	pthread_mutex_lock(&d->lock);
	c = get_context(d, context);
	if (!c || c->target < 0) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_CONTEXT;
	}
	ci = c - d->contexts;
	vp9 = c->fourcc == V4L2_PIX_FMT_VP9;
	s = &d->surfaces[c->target];
	c->target = -1;
	if (c->failed) {
		if (!vp9)
			s->state = S_FAILED;
		goto out;
	}
	if (c->parked && context_unpark(d, c) < 0) {
		s->state = S_FAILED;
		goto out;
	}
	c->last_use = now_ms();
	if (c->fourcc == V4L2_PIX_FMT_AV1)
		ok = av1_picture(d, c, &p);
	else
		ok = vp9 ? vp9_picture(c, s, &p) : nal_picture(c, s, &p);
	if (p.s)
		s = p.s;
	if (!ok) {
		if (!vp9)
			s->state = S_FAILED;
		st = p.st;
		goto out;
	}
	if (!c->capturing && !p.start) {
		/* The decoder finds its headers in a key frame; what comes before one is lost anyway */
		dbg("a picture before the first key frame is dropped");
		c->sps_len = 0;
		st = VA_STATUS_SUCCESS;
		goto out;
	}
	if (c->drain != D_NO && !p.start) {
		dbg("the decoder has lost the reference pictures in a drain");
		c->failed = true;
		s->state = S_FAILED;
		goto out;
	}
	/* A key frame is the chance to go back from software, or from copies after old pictures */
	again = c->soft ? p.start && make_room(d, c) :
		c->drain != D_NO || p.other || (p.start && c->replayed && s->own);
	if (c->capturing && again && context_restart(d, c) < 0) {
		s->state = S_FAILED;
		goto out;
	}
	if (history_point(c, &p) && c->soft && make_room(d, c)) {
		context_detach(d, c);
		c->parked = true;
		if (context_unpark(d, c) < 0) {
			s->state = S_FAILED;
			goto out;
		}
	}
	s->ctx = ci;
	s->ctx_gen = gen = c->gen;
	c->first = s - d->surfaces;

	cookie = ++c->seq;
	if (p.hold) {
		s->state = S_PENDING;
		s->cookie = c->last_cookie = cookie;
		c->last_state = L_HELD;
		st = VA_STATUS_SUCCESS;
		goto wait;
	}
	if (p.shown) {
		s->state = S_PENDING;
		s->cookie = cookie;
		feed_frames(d, c, 0);
		if (c->failed) {
			s->state = S_FAILED;
			goto out;
		}
	}
	if (p.start)
		history_clear(c);
	if (submit(d, c, &p, p.data, p.len, cookie) < 0) {
		/* The pictures after it would refer to it, or get into the memory queued for it */
		if (!vp9 || c->import)
			c->failed = true;
		s->state = S_FAILED;
		goto out;
	}
	if (p.again) {
		/* Decoded and not shown: have the decoder put it out all the same */
		if (submit(d, c, &p, &p.again, 1, cookie) < 0) {
			c->failed |= c->import;
			s->state = S_FAILED;
			goto out;
		}
	}
	if (c->soft && s->state == S_PENDING)	/* damaged: there will be no frame */
		s->state = S_FAILED;
	if (wait_headers(d, c) < 0) {
		s->state = S_FAILED;
		goto out;
	}
	take_frames(d, c, ci);
	st = VA_STATUS_SUCCESS;
wait:
	/* Nobody is going to ask whether the frame is there. The lock is not held all the time: look again */
	if (s->own && s->state == S_PENDING) {
		st = surface_wait(d, s, SUBMIT_WAIT_MS);
		if (st != VA_STATUS_SUCCESS && c->used && c->gen == gen)
			c->failed = true;
	} else if (s->own && s->state == S_FAILED) {
		st = VA_STATUS_ERROR_DECODING_ERROR;
	}
out:
	c->last_use = now_ms();
	pthread_mutex_unlock(&d->lock);
	return st;
}

/* VA-API: reading a frame with the CPU (slow: the buffers are not cached memory) */

static VAStatus va_QueryImageFormats(VADriverContextP ctx, VAImageFormat *list, int *num)
{
	(void)ctx;
	memset(list, 0, N_IMAGE_FORMAT * sizeof(*list));
	list[0].fourcc = VA_FOURCC_NV12;
	list[0].byte_order = VA_LSB_FIRST;
	list[0].bits_per_pixel = 12;
	list[1].fourcc = VA_FOURCC_P010;
	list[1].byte_order = VA_LSB_FIRST;
	list[1].bits_per_pixel = 24;
	*num = N_IMAGE_FORMAT;
	return VA_STATUS_SUCCESS;
}

static VAStatus va_CreateImage(VADriverContextP ctx, VAImageFormat *format, int width, int height, VAImage *out)
{
	struct driver *d = drv(ctx);
	VAStatus st;
	VAImage va;
	bool ten = format->fourcc == VA_FOURCC_P010;
	int i, w = ((width + 1) & ~1) << ten, h = (height + 1) & ~1;

	if (format->fourcc != VA_FOURCC_NV12 && !ten)
		return VA_STATUS_ERROR_INVALID_IMAGE_FORMAT;
	if (width <= 0 || height <= 0 || width > MAX_W || height > MAX_H)
		return VA_STATUS_ERROR_INVALID_PARAMETER;
	memset(&va, 0, sizeof(va));
	va.format = *format;
	va.width = width;
	va.height = height;
	va.data_size = w * h * 3 / 2;
	va.num_planes = 2;
	va.pitches[0] = w;
	va.pitches[1] = w;
	va.offsets[1] = w * h;
	st = va_CreateBuffer(ctx, VA_INVALID_ID, VAImageBufferType, va.data_size, 1, NULL, &va.buf);
	if (st != VA_STATUS_SUCCESS)
		return st;
	st = VA_STATUS_ERROR_MAX_NUM_EXCEEDED;
	pthread_mutex_lock(&d->lock);
	for (i = 0; i < N_IMAGE; i++) {
		if (d->images[i].used)
			continue;
		va.image_id = ID_IMAGE + i;
		d->images[i].used = true;
		d->images[i].va = va;
		*out = va;
		st = VA_STATUS_SUCCESS;
		break;
	}
	pthread_mutex_unlock(&d->lock);
	if (st != VA_STATUS_SUCCESS)
		va_DestroyBuffer(ctx, va.buf);
	return st;
}

static VAStatus va_DestroyImage(VADriverContextP ctx, VAImageID id)
{
	struct driver *d = drv(ctx);
	VABufferID buf = VA_INVALID_ID;
	struct image *im;

	pthread_mutex_lock(&d->lock);
	im = get_image(d, id);
	if (im) {
		buf = im->va.buf;
		im->used = false;
	}
	pthread_mutex_unlock(&d->lock);
	if (!im)
		return VA_STATUS_ERROR_INVALID_IMAGE;
	va_DestroyBuffer(ctx, buf);
	return VA_STATUS_SUCCESS;
}

static VAStatus va_GetImage(VADriverContextP ctx, VASurfaceID surface, int x, int y, unsigned int width,
			    unsigned int height, VAImageID image)
{
	struct driver *d = drv(ctx);
	struct surface *s;
	struct image *im;
	struct buffer *b;
	const uint8_t *src;
	uint8_t *dst;
	unsigned int row;
	VAStatus st;

	pthread_mutex_lock(&d->lock);
	s = get_surface(d, surface);
	st = s ? surface_wait(d, s, EXPORT_WAIT_MS) : VA_STATUS_ERROR_INVALID_SURFACE;
	im = get_image(d, image);
	b = im ? get_buffer(d, im->va.buf) : NULL;
	if (st == VA_STATUS_SUCCESS && !b)
		st = VA_STATUS_ERROR_INVALID_IMAGE;
	if (st == VA_STATUS_SUCCESS && s->state != S_READY)
		st = VA_STATUS_ERROR_INVALID_SURFACE;
	if (st == VA_STATUS_SUCCESS && s->ten != (im->va.format.fourcc == VA_FOURCC_P010))
		st = VA_STATUS_ERROR_INVALID_IMAGE_FORMAT;
	if (st == VA_STATUS_SUCCESS &&
	    (x < 0 || y < 0 || (x & 1) || (y & 1) || x + width > (unsigned int)s->width ||
	     y + height > (unsigned int)s->height || (x + width) << s->ten > s->stride || y + height > s->lines ||
	     width > im->va.width || height > im->va.height))
		st = VA_STATUS_ERROR_INVALID_PARAMETER;
	if (st != VA_STATUS_SUCCESS) {
		pthread_mutex_unlock(&d->lock);
		return st;
	}
	src = mmap(NULL, s->size, PROT_READ, MAP_SHARED, s->fd, 0);
	if (src == MAP_FAILED) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_OPERATION_FAILED;
	}
	if (s->own)
		cpu_access(s->fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
	dst = b->data;
	for (row = 0; row < height; row++)
		memcpy(dst + im->va.offsets[0] + (size_t)row * im->va.pitches[0],
		       src + (size_t)(y + row) * s->stride + (x << s->ten), width << s->ten);
	for (row = 0; row < (height + 1) / 2; row++)
		memcpy(dst + im->va.offsets[1] + (size_t)row * im->va.pitches[1],
		       src + (size_t)s->stride * s->lines + (size_t)(y / 2 + row) * s->stride +
		       (x << s->ten), ((width + 1) & ~1u) << s->ten);
	if (s->own)
		cpu_access(s->fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
	munmap((void *)src, s->size);
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

/* VA-API: the rest */

static VAStatus va_unsupported(VADriverContextP ctx)
{
	(void)ctx;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VAStatus va_QueryDisplayAttributes(VADriverContextP ctx, VADisplayAttribute *list, int *num)
{
	(void)ctx;
	(void)list;
	*num = 0;
	return VA_STATUS_SUCCESS;
}

static VAStatus va_Terminate(VADriverContextP ctx)
{
	struct driver *d = drv(ctx);
	int i;

	pthread_mutex_lock(&d->lock);
	d->stop = true;
	pthread_cond_signal(&d->opened);
	pthread_mutex_unlock(&d->lock);
	if (d->idle_runs)
		pthread_join(d->idle, NULL);
	pthread_mutex_lock(&d->lock);
	for (i = 0; i < N_CONTEXT; i++)
		if (d->contexts[i].used)
			context_close(d, &d->contexts[i]);
	for (i = 0; i < N_SURFACE; i++)
		if (d->surfaces[i].used && d->surfaces[i].fd >= 0)
			close(d->surfaces[i].fd);
	for (i = 0; i < N_BUFFER; i++)
		free(d->buffers[i].data);
	pthread_mutex_unlock(&d->lock);
	pthread_mutex_destroy(&d->lock);
	pthread_cond_destroy(&d->opened);
	if (d->panel >= 0)
		close(d->panel);
	free(d);
	ctx->pDriverData = NULL;
	return VA_STATUS_SUCCESS;
}

static VAStatus driver_init(VADriverContextP ctx)
{
	struct VADriverVTable *vt = ctx->vtable;
	struct driver *d = calloc(1, sizeof(*d));
	pthread_condattr_t monotonic;

	if (!d)
		return VA_STATUS_ERROR_ALLOCATION_FAILED;
	if (find_node(d->node, sizeof(d->node)) < 0) {
		dbg("no " DECODER_NAME " among the video devices");
		free(d);
		return VA_STATUS_ERROR_UNKNOWN;
	}
	pthread_mutex_init(&d->lock, NULL);
	pthread_condattr_init(&monotonic);
	pthread_condattr_setclock(&monotonic, CLOCK_MONOTONIC);
	pthread_cond_init(&d->opened, &monotonic);
	pthread_condattr_destroy(&monotonic);
	d->panel = open_panel();
	d->va = ctx;

	vt->vaTerminate = va_Terminate;
	vt->vaQueryConfigProfiles = va_QueryConfigProfiles;
	vt->vaQueryConfigEntrypoints = va_QueryConfigEntrypoints;
	vt->vaGetConfigAttributes = va_GetConfigAttributes;
	vt->vaCreateConfig = va_CreateConfig;
	vt->vaDestroyConfig = va_DestroyConfig;
	vt->vaQueryConfigAttributes = va_QueryConfigAttributes;
	vt->vaCreateSurfaces = va_CreateSurfaces;
	vt->vaDestroySurfaces = va_DestroySurfaces;
	vt->vaCreateContext = va_CreateContext;
	vt->vaDestroyContext = va_DestroyContext;
	vt->vaCreateBuffer = va_CreateBuffer;
	vt->vaBufferSetNumElements = va_BufferSetNumElements;
	vt->vaMapBuffer = va_MapBuffer;
	vt->vaUnmapBuffer = va_UnmapBuffer;
	vt->vaDestroyBuffer = va_DestroyBuffer;
	vt->vaBeginPicture = va_BeginPicture;
	vt->vaRenderPicture = va_RenderPicture;
	vt->vaEndPicture = va_EndPicture;
	vt->vaSyncSurface = va_SyncSurface;
	vt->vaQuerySurfaceStatus = va_QuerySurfaceStatus;
	vt->vaQuerySurfaceError = (void *)va_unsupported;
	vt->vaPutSurface = (void *)va_unsupported;
	vt->vaQueryImageFormats = va_QueryImageFormats;
	vt->vaCreateImage = va_CreateImage;
	vt->vaDeriveImage = (void *)va_unsupported;
	vt->vaDestroyImage = va_DestroyImage;
	vt->vaSetImagePalette = (void *)va_unsupported;
	vt->vaGetImage = va_GetImage;
	vt->vaPutImage = (void *)va_unsupported;
	vt->vaQuerySubpictureFormats = (void *)va_unsupported;
	vt->vaCreateSubpicture = (void *)va_unsupported;
	vt->vaDestroySubpicture = (void *)va_unsupported;
	vt->vaSetSubpictureImage = (void *)va_unsupported;
	vt->vaSetSubpictureChromakey = (void *)va_unsupported;
	vt->vaSetSubpictureGlobalAlpha = (void *)va_unsupported;
	vt->vaAssociateSubpicture = (void *)va_unsupported;
	vt->vaDeassociateSubpicture = (void *)va_unsupported;
	vt->vaQueryDisplayAttributes = va_QueryDisplayAttributes;
	vt->vaGetDisplayAttributes = (void *)va_unsupported;
	vt->vaSetDisplayAttributes = (void *)va_unsupported;
	vt->vaBufferInfo = va_BufferInfo;
	vt->vaLockSurface = (void *)va_unsupported;
	vt->vaUnlockSurface = (void *)va_unsupported;
	vt->vaGetSurfaceAttributes = (void *)va_unsupported;
	vt->vaCreateSurfaces2 = va_CreateSurfaces2;
	vt->vaQuerySurfaceAttributes = va_QuerySurfaceAttributes;
	vt->vaAcquireBufferHandle = (void *)va_unsupported;
	vt->vaReleaseBufferHandle = (void *)va_unsupported;
	vt->vaExportSurfaceHandle = va_ExportSurfaceHandle;
	vt->vaSyncSurface2 = va_SyncSurface2;
#if VA_CHECK_VERSION(1, 21, 0)
	vt->vaMapBuffer2 = va_MapBuffer2;
#endif

	ctx->version_major = VA_MAJOR_VERSION;
	ctx->version_minor = VA_MINOR_VERSION;
	ctx->max_profiles = N_CODEC;
	ctx->max_entrypoints = 1;
	ctx->max_attributes = 8;
	ctx->max_image_formats = N_IMAGE_FORMAT;
	ctx->max_subpic_formats = 1;
	ctx->max_display_attributes = 1;
	ctx->str_vendor = "buntOS MT6897 video decoder (V4L2)";
	ctx->pDriverData = d;
	dbg("decoder at %s", d->node);
	return VA_STATUS_SUCCESS;
}

/* libva looks for the name of its own version first and for older ones after it */
__attribute__((visibility("default"))) VAStatus __vaDriverInit_1_0(VADriverContextP ctx);
VAStatus __vaDriverInit_1_0(VADriverContextP ctx)
{
	return driver_init(ctx);
}

#if defined(VA_DRIVER_INIT_FUNC) && VA_MINOR_VERSION > 0
__attribute__((visibility("default"))) VAStatus VA_DRIVER_INIT_FUNC(VADriverContextP ctx);
VAStatus VA_DRIVER_INIT_FUNC(VADriverContextP ctx)
{
	return driver_init(ctx);
}
#endif
