// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 buntOS contributors
/*
 * A stand-in for the decoder mt6897-vdec and the GPU driver panthor, so that the
 * VA-API driver can be tested on a computer without them. It is loaded with
 * LD_PRELOAD into the program that decodes. /dev/video0 is then a stateful
 * decoder made of libavcodec, and /dev/dri/renderD128 can make buffer objects.
 *
 * It behaves like the kernel driver where the VA-API driver depends on it: one
 * open file at a time, frames taken in the order of the buffers queued for them,
 * and no word about a picture that cannot be decoded.
 *
 * MOCK_ALIGN=<w>,<h> sets the layout of the frames (as measured: 16,32 for H.264, else 64,64), MOCK_LOG=1 counts at the end.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <drm/panthor_drm.h>
#include <linux/dma-buf.h>
#include <linux/videodev2.h>
#include <libavcodec/avcodec.h>
#include <libavutil/pixdesc.h>
#include <xf86drm.h>

#define MAXB 32
#define MAXF 64
#define MAP_UNIT 0x10000000ull	/* the offset of a buffer in the file says which it is */

struct buf {
	int fd;			/* its memory: ours, or what the application brought */
	size_t len, used;
	struct timeval ts;
	unsigned int flags;
};

struct queue {
	struct buf b[MAXB];
	int n, todo[MAXB], ntodo, done[MAXB], ndone;
	uint32_t memory;
	bool on;
};

static struct {
	int fd;
	uint32_t fourcc;
	size_t bs_size;
	struct queue out, cap;
	AVCodecContext *dec;
	AVFrame *frames[MAXF];
	struct timeval fts[MAXF];
	int nframes;
	bool header, event, sub;
	bool ten;		/* 10 bits: the frames go out as P010 */
	uint32_t w, h;
	int64_t seq;
} s = { .fd = -1 };

static int drm_fd = -1, bo[4096], sessions, busy, imported, copied_out, lost;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;

#define REAL(name) ({ static __typeof__(name) *p_; if (!p_) p_ = dlsym(RTLD_NEXT, #name); p_; })

__attribute__((destructor)) static void at_end(void)
{
	if (getenv("MOCK_LOG") && sessions)
		fprintf(stderr, "mock: sessions %d, refused %d, frames into the application's memory %d, into own %d, lost %d\n",
			sessions, busy, imported, copied_out, lost);
}

static int mem(size_t len)
{
	int fd = memfd_create("mock", MFD_CLOEXEC);

	if (fd >= 0 && ftruncate(fd, len) < 0)
		abort();
	return fd;
}

static int mock_open(const char *path, int *fd)
{
	if (!strcmp(path, "/dev/dri/renderD128")) {
		*fd = drm_fd = mem(4096);
		return 1;
	}
	if (strcmp(path, "/dev/video0"))
		return !strncmp(path, "/dev/video", 10) ? (errno = ENOENT, *fd = -1, 1) : 0;
	pthread_mutex_lock(&lock);
	if (s.fd >= 0) {
		busy++;
		errno = EBUSY;
		*fd = -1;
	} else {
		memset(&s, 0, sizeof(s));
		*fd = s.fd = mem(4096);
		s.fourcc = V4L2_PIX_FMT_H264;
	}
	pthread_mutex_unlock(&lock);
	return 1;
}

int open(const char *path, int flags, ...)
{
	va_list ap;
	int mode, fd;

	va_start(ap, flags);
	mode = flags & (O_CREAT | O_TMPFILE) ? va_arg(ap, int) : 0;
	va_end(ap);
	return mock_open(path, &fd) ? fd : REAL(open)(path, flags, mode);
}

int open64(const char *path, int flags, ...)
{
	va_list ap;
	int mode, fd;

	va_start(ap, flags);
	mode = flags & (O_CREAT | O_TMPFILE) ? va_arg(ap, int) : 0;
	va_end(ap);
	return mock_open(path, &fd) ? fd : REAL(open64)(path, flags, mode);
}

int __open_2(const char *path, int flags) { return open(path, flags); }
int __open64_2(const char *path, int flags) { return open64(path, flags); }

static void queue_clear(struct queue *q)
{
	int i;

	for (i = 0; i < q->n; i++)
		if (q->b[i].fd > 0)
			REAL(close)(q->b[i].fd);
	memset(q, 0, sizeof(*q));
}

int close(int fd)
{
	if (fd >= 0 && fd == s.fd) {
		pthread_mutex_lock(&lock);
		queue_clear(&s.out);
		queue_clear(&s.cap);
		while (s.nframes)
			av_frame_free(&s.frames[--s.nframes]);
		avcodec_free_context(&s.dec);
		s.fd = -1;
		pthread_mutex_unlock(&lock);
	}
	if (fd >= 0 && fd == drm_fd)
		drm_fd = -1;
	return REAL(close)(fd);
}

void *mmap(void *a, size_t len, int prot, int flags, int fd, off_t off)
{
	if (fd >= 0 && fd == s.fd) {
		struct queue *q = off / MAP_UNIT >= MAXB ? &s.cap : &s.out;

		fd = q->b[off / MAP_UNIT % MAXB].fd;
		off = 0;
	}
	return REAL(mmap)(a, len, prot, flags, fd, off);
}

void *mmap64(void *a, size_t len, int prot, int flags, int fd, off64_t off)
{
	return mmap(a, len, prot, flags, fd, off);
}

/* The parts of libdrm that ask what kind of device it is */
int drmGetNodeTypeFromFd(int fd)
{
	return fd >= 0 && fd == drm_fd ? DRM_NODE_RENDER : -1;
}

drmVersionPtr drmGetVersion(int fd)
{
	drmVersionPtr v;

	if (fd < 0 || fd != drm_fd)
		return NULL;
	v = calloc(1, sizeof(*v));
	v->name = strdup("panthor");
	v->name_len = 7;
	v->date = strdup("");
	v->desc = strdup("mock");
	return v;
}

void drmFreeVersion(drmVersionPtr v)
{
	if (v) {
		free(v->name);
		free(v->date);
		free(v->desc);
		free(v);
	}
}

static uint32_t up(uint32_t v, int which)
{
	const char *e = getenv("MOCK_ALIGN");
	unsigned int a[2] = { 64, 64 };

	if (s.fourcc == V4L2_PIX_FMT_H264) {
		a[0] = 16;
		a[1] = 32;
	}
	if (e)
		sscanf(e, "%u,%u", &a[0], &a[1]);
	return (v + a[which] - 1) / a[which] * a[which];
}

static size_t frame_size(void)
{
	return ((size_t)up(s.w, 0) << s.ten) * up(s.h, 1) * 3 / 2;
}

/* Finished frames into the buffers that wait for one, first to first */
static void deliver(void)
{
	while (s.cap.on && s.nframes && s.cap.ntodo) {
		int i = s.cap.todo[0], y, x;
		struct buf *b = &s.cap.b[i];
		AVFrame *f = s.frames[0];
		uint32_t stride = up(s.w, 0) << s.ten, lines = up(s.h, 1);
		uint8_t *p = REAL(mmap)(NULL, frame_size(), PROT_READ | PROT_WRITE, MAP_SHARED, b->fd, 0);

		memmove(s.cap.todo, s.cap.todo + 1, --s.cap.ntodo * sizeof(int));
		b->flags = 0;
		if (p == MAP_FAILED) {
			b->flags = V4L2_BUF_FLAG_ERROR;
		} else if (s.ten) {
			for (y = 0; y < f->height * 3 / 2; y++) {
				bool luma = y < f->height;
				int row = luma ? y : y - f->height;
				uint16_t *o = (uint16_t *)(p + (size_t)(luma ? row : (int)lines + row) * stride);

				if (row >= (int)(luma ? lines : lines / 2))
					continue;
				for (x = 0; x < f->width && x < (int)stride / 2; x++) {
					int from = luma ? 0 : 1 + (x & 1);

					o[x] = ((uint16_t *)(f->data[from] + row * f->linesize[from]))[luma ? x : x / 2] << 6;
				}
			}
			munmap(p, frame_size());
		} else {
			for (y = 0; y < f->height && y < (int)lines; y++)
				memcpy(p + (size_t)y * stride, f->data[0] + y * f->linesize[0],
				       f->width < (int)stride ? f->width : (int)stride);
			for (y = 0; y < (f->height + 1) / 2 && y < (int)lines / 2; y++)
				for (x = 0; x < (f->width + 1) / 2 && x < (int)stride / 2; x++) {
					uint8_t *o = p + (size_t)(lines + y) * stride + 2 * x;

					o[0] = f->data[1][y * f->linesize[1] + x];
					o[1] = f->data[2][y * f->linesize[2] + x];
				}
			munmap(p, frame_size());
		}
		if (s.cap.memory == V4L2_MEMORY_DMABUF)
			imported++;
		else
			copied_out++;
		b->used = frame_size();
		b->ts = s.fts[0];
		s.cap.done[s.cap.ndone++] = i;
		av_frame_free(&s.frames[0]);
		s.nframes--;
		memmove(s.frames, s.frames + 1, s.nframes * sizeof(s.frames[0]));
		memmove(s.fts, s.fts + 1, s.nframes * sizeof(s.fts[0]));
	}
}

/*
 * libavcodec never gives out H.264 pictures in another order than that of display,
 * and the firmware does when the stream says that nothing is reordered. So take
 * each picture where it is decoded.
 */
static AVFrame *kept;

static int keep_buffer(struct AVCodecContext *c, AVFrame *f, int flags)
{
	int r = avcodec_default_get_buffer2(c, f, flags);

	if (r >= 0) {
		av_frame_free(&kept);
		kept = av_frame_clone(f);
	}
	return r;
}

static void frame_out(AVFrame *f, struct timeval ts)
{
	if (!s.header) {
		s.w = s.dec->width;
		s.h = s.dec->height;
		s.header = s.event = true;
		s.ten = f->format == AV_PIX_FMT_YUV420P10LE;
	}
	if ((s.ten ? f->format != AV_PIX_FMT_YUV420P10LE : f->format != AV_PIX_FMT_YUV420P && f->format != AV_PIX_FMT_YUVJ420P) ||
	    s.nframes == MAXF)
		abort();
	s.fts[s.nframes] = ts;
	s.frames[s.nframes++] = f;
}

static void decode(int i)
{
	struct buf *b = &s.out.b[i];
	AVPacket *pkt = av_packet_alloc();
	AVFrame *f;
	uint8_t *p = REAL(mmap)(NULL, b->len, PROT_READ, MAP_SHARED, b->fd, 0);
	int r;

	if (!s.dec) {
		const AVCodec *c = s.fourcc == V4L2_PIX_FMT_AV1 ? avcodec_find_decoder_by_name("libdav1d") :
			avcodec_find_decoder(s.fourcc == V4L2_PIX_FMT_VP9 ? AV_CODEC_ID_VP9 :
					     s.fourcc == V4L2_PIX_FMT_HEVC ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264);

		s.dec = avcodec_alloc_context3(c);
		s.dec->flags |= AV_CODEC_FLAG_LOW_DELAY;
		if (s.fourcc == V4L2_PIX_FMT_H264)
			s.dec->get_buffer2 = keep_buffer;
		s.dec->thread_count = 1;
		if (avcodec_open2(s.dec, c, NULL) < 0)
			abort();
	}
	if (av_new_packet(pkt, b->used) < 0)
		abort();
	memcpy(pkt->data, p, b->used);
	munmap(p, b->len);
	r = avcodec_send_packet(s.dec, pkt);
	av_packet_free(&pkt);
	if (r < 0)
		lost++;
	while (f = av_frame_alloc(), avcodec_receive_frame(s.dec, f) >= 0) {
		if (s.dec->get_buffer2 == keep_buffer)
			av_frame_free(&f);
		else
			frame_out(f, b->ts);
	}
	av_frame_free(&f);
	if (kept)
		frame_out(kept, b->ts);
	kept = NULL;
	s.out.done[s.out.ndone++] = i;
}

static int v4l2(unsigned long req, void *arg)
{
	struct v4l2_buffer *b = arg;
	struct queue *q = &s.out;
	int i;

#define FAIL(e) do { errno = (e); return -1; } while (0)
	switch (req) {
	case VIDIOC_QUERYCAP: {
		struct v4l2_capability *c = arg;

		memset(c, 0, sizeof(*c));
		strcpy((char *)c->driver, "mt6897-vdec");
		return 0;
	}
	case VIDIOC_S_FMT: {
		struct v4l2_format *f = arg;

		s.fourcc = f->fmt.pix_mp.pixelformat;
		s.bs_size = f->fmt.pix_mp.plane_fmt[0].sizeimage;
		s.bs_size = f->fmt.pix_mp.plane_fmt[0].sizeimage = s.bs_size < 1 << 20 ? 1 << 20 : s.bs_size;
		return 0;
	}
	case VIDIOC_G_FMT: {
		struct v4l2_format *f = arg;

		if (!s.header)
			FAIL(EINVAL);
		f->fmt.pix_mp.pixelformat = s.ten ? V4L2_PIX_FMT_P010 : V4L2_PIX_FMT_NV12;
		f->fmt.pix_mp.num_planes = 1;
		f->fmt.pix_mp.width = up(s.w, 0);
		f->fmt.pix_mp.height = up(s.h, 1);
		f->fmt.pix_mp.plane_fmt[0].bytesperline = up(s.w, 0) << s.ten;
		f->fmt.pix_mp.plane_fmt[0].sizeimage = frame_size();
		return 0;
	}
	case VIDIOC_REQBUFS: {
		struct v4l2_requestbuffers *r = arg;

		q = r->type == V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE ? &s.cap : q;
		queue_clear(q);
		q->memory = r->memory;
		r->count = q->n = r->count > MAXB ? MAXB : r->count;
		for (i = 0; i < q->n; i++) {
			q->b[i].len = q == &s.cap ? frame_size() : s.bs_size;
			q->b[i].fd = q->memory == V4L2_MEMORY_MMAP ? mem(q->b[i].len) : -1;
		}
		return 0;
	}
	case VIDIOC_CREATE_BUFS: {
		struct v4l2_create_buffers *r = arg;

		if (s.cap.n >= MAXB || s.cap.memory != V4L2_MEMORY_MMAP)
			FAIL(EINVAL);
		r->index = s.cap.n;
		r->count = 1;
		s.cap.b[s.cap.n].len = frame_size();
		s.cap.b[s.cap.n++].fd = mem(frame_size());
		return 0;
	}
	case VIDIOC_SUBSCRIBE_EVENT:
		s.sub = true;
		return 0;
	case VIDIOC_QUERYBUF:
		b->m.planes[0].length = s.out.b[b->index].len;
		b->m.planes[0].m.mem_offset = b->index * MAP_UNIT;
		return 0;
	case VIDIOC_EXPBUF: {
		struct v4l2_exportbuffer *e = arg;

		e->fd = fcntl(s.cap.b[e->index].fd, F_DUPFD_CLOEXEC, 0);
		return 0;
	}
	case VIDIOC_QBUF:
		q = b->type == V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE ? &s.cap : q;
		if ((int)b->index >= q->n || b->memory != q->memory)
			FAIL(EINVAL);
		for (i = 0; i < q->ntodo; i++)
			if (q->todo[i] == (int)b->index)
				FAIL(EINVAL);
		for (i = 0; i < q->ndone; i++)
			if (q->done[i] == (int)b->index)
				FAIL(EINVAL);
		if (q == &s.cap) {
			if (q->memory == V4L2_MEMORY_DMABUF) {
				if (lseek(b->m.planes[0].m.fd, 0, SEEK_END) < (off_t)frame_size())
					FAIL(EINVAL);
				if (q->b[b->index].fd > 0)
					REAL(close)(q->b[b->index].fd);
				q->b[b->index].fd = fcntl(b->m.planes[0].m.fd, F_DUPFD_CLOEXEC, 0);
			}
			q->todo[q->ntodo++] = b->index;
		} else {
			q->b[b->index].used = b->m.planes[0].bytesused;
			q->b[b->index].ts = b->timestamp;
			decode(b->index);
		}
		deliver();
		return 0;
	case VIDIOC_DQBUF:
		q = b->type == V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE ? &s.cap : q;
		if (b->memory != q->memory && q->n)
			FAIL(EINVAL);
		if (!q->ndone)
			FAIL(EAGAIN);
		i = q->done[0];
		memmove(q->done, q->done + 1, --q->ndone * sizeof(int));
		b->index = i;
		b->flags = q->b[i].flags;
		b->timestamp = q->b[i].ts;
		b->m.planes[0].bytesused = q->b[i].used;
		return 0;
	case VIDIOC_STREAMON:
		if (*(int *)arg == V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE) {
			s.cap.on = true;
			deliver();
		} else {
			/* MOCK_OTHER=,3,5,: another program has the session at these starts */
			static int starts;
			const char *e = getenv("MOCK_OTHER");
			char want[16];

			snprintf(want, sizeof(want), ",%d,", ++starts);
			if (e && strstr(e, want)) {
				errno = EBUSY;
				return -1;
			}
			s.out.on = true;
			sessions++;
		}
		return 0;
	case VIDIOC_STREAMOFF:
	case VIDIOC_DECODER_CMD:
		return 0;
	case VIDIOC_DQEVENT: {
		struct v4l2_event *e = arg;

		if (!s.event)
			FAIL(ENOENT);
		s.event = false;
		memset(e, 0, sizeof(*e));
		e->type = V4L2_EVENT_SOURCE_CHANGE;
		return 0;
	}
	}
	fprintf(stderr, "mock: unknown V4L2 request %#lx\n", req);
	FAIL(ENOTTY);
}

static int gpu(unsigned long req, void *arg)
{
	static int next = 1;

	switch (req) {
	case DRM_IOCTL_PANTHOR_BO_CREATE: {
		struct drm_panthor_bo_create *c = arg;

		c->size = (c->size + 4095) & ~4095ull;
		c->handle = next++ % 4096;
		bo[c->handle] = mem(c->size);
		return 0;
	}
	case DRM_IOCTL_PRIME_HANDLE_TO_FD: {
		struct drm_prime_handle *h = arg;

		h->fd = fcntl(bo[h->handle], F_DUPFD_CLOEXEC, 0);
		return 0;
	}
	case DRM_IOCTL_VERSION: {	/* a browser has its own drmGetVersion() */
		struct drm_version *v = arg;

		if (v->name && v->name_len)
			memcpy(v->name, "panthor", v->name_len < 7 ? v->name_len : 7);
		v->version_major = 1;
		v->version_minor = v->version_patchlevel = 0;
		v->name_len = 7;
		v->date_len = v->desc_len = 0;
		return 0;
	}
	case DRM_IOCTL_GEM_CLOSE:
		return REAL(close)(bo[((struct drm_gem_close *)arg)->handle]);
	}
	FAIL(ENOTTY);
}

int ioctl(int fd, unsigned long req, ...)
{
	va_list ap;
	void *arg;
	int r;

	va_start(ap, req);
	arg = va_arg(ap, void *);
	va_end(ap);
	if (req == DMA_BUF_IOCTL_SYNC && REAL(ioctl)(fd, req, arg) < 0)
		return 0;	/* ordinary memory has nothing to do here */
	if (fd >= 0 && fd == s.fd) {
		pthread_mutex_lock(&lock);
		r = v4l2(req, arg);
		pthread_mutex_unlock(&lock);
		return r;
	}
	if (fd >= 0 && fd == drm_fd)
		return gpu(req, arg);
	return REAL(ioctl)(fd, req, arg);
}

int poll(struct pollfd *p, nfds_t n, int timeout)
{
	if (n == 1 && p->fd >= 0 && p->fd == s.fd) {
		pthread_mutex_lock(&lock);
		p->revents = p->events & ((s.event ? POLLPRI : 0) | (s.cap.ndone ? POLLIN : 0) |
					  (s.out.ndone ? POLLOUT : 0));
		pthread_mutex_unlock(&lock);
		if (!p->revents && timeout > 0)
			usleep(timeout * 1000);
		return !!p->revents;
	}
	return REAL(poll)(p, n, timeout);
}

int __poll_chk(struct pollfd *p, nfds_t n, int timeout, size_t len)
{
	(void)len;
	return poll(p, n, timeout);
}
