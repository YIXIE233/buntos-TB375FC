// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 buntOS contributors
/*
 * The hardware decodes one video at a time. When a video that was paused goes on
 * while another one plays, an application such as Chromium cannot change to its
 * own software decoder in the middle of the stream: it would stop with an error.
 * So the driver decodes that stream in software itself, until a key frame comes
 * while the hardware is free.
 *
 * libavcodec is loaded only then, so nothing depends on it. Without it, or if
 * this file was built without its headers, that one case ends in an error.
 */
#define _GNU_SOURCE
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

#include "mt6897_soft.h"

#if __has_include(<libavcodec/avcodec.h>)
#include <dlfcn.h>
#include <linux/videodev2.h>
#include <libavcodec/avcodec.h>

#define STR_(x) #x
#define STR(x) STR_(x)
#define LIBRARY "libavcodec.so." STR(LIBAVCODEC_VERSION_MAJOR)

#define FUNCTIONS(F) \
	F(avcodec_find_decoder) F(avcodec_find_decoder_by_name) F(avcodec_alloc_context3) F(avcodec_open2) \
	F(avcodec_free_context) F(avcodec_send_packet) F(avcodec_receive_frame) F(avcodec_default_get_buffer2) \
	F(av_packet_alloc) F(av_packet_free) F(av_new_packet) F(av_frame_alloc) F(av_frame_free) F(av_frame_clone) \
	F(av_frame_move_ref) F(av_frame_unref)

static struct {
#define F(name) __typeof__(name) *name;
	FUNCTIONS(F)
#undef F
} av;

struct soft {
	AVCodecContext *dec;
	AVFrame *frame, *next;
	AVFrame *made;		/* H.264: the picture that is being decoded */
};

static int load(void)
{
	static int state;	/* under the lock of the driver */
	void *lib;

	if (state)
		return state;
	state = -1;
	/*
	 * Not RTLD_DEEPBIND: Chromium brings its own malloc(), and memory that libc
	 * takes from that one would then go back to the free() of libc.
	 */
	lib = dlopen(LIBRARY, RTLD_NOW | RTLD_LOCAL);
	if (!lib)
		return state;
#define F(name) \
	av.name = (__typeof__(av.name))dlsym(lib, #name); \
	if (!av.name) \
		return state;
	FUNCTIONS(F)
#undef F
	state = 1;
	return state;
}

/*
 * libavcodec gives H.264 pictures out in the order of display, and VA-API wants
 * them as they are decoded. So take each one where its memory is made.
 */
static int keep_buffer(AVCodecContext *c, AVFrame *f, int flags)
{
	struct soft *s = c->opaque;
	int r = av.avcodec_default_get_buffer2(c, f, flags);

	if (r >= 0) {
		av.av_frame_free(&s->made);
		s->made = av.av_frame_clone(f);
	}
	return r;
}

struct soft *soft_open(uint32_t fourcc, const char **why)
{
	const AVCodec *codec = NULL;
	struct soft *s;

	*why = "no " LIBRARY;
	if (load() < 0)
		return NULL;
	*why = "no software decoder for this codec";
	switch (fourcc) {
	case V4L2_PIX_FMT_H264:
		codec = av.avcodec_find_decoder(AV_CODEC_ID_H264);
		break;
	case V4L2_PIX_FMT_HEVC:
		codec = av.avcodec_find_decoder(AV_CODEC_ID_HEVC);
		break;
	case V4L2_PIX_FMT_VP9:
		codec = av.avcodec_find_decoder(AV_CODEC_ID_VP9);
		break;
	case V4L2_PIX_FMT_AV1:	/* the one with its own name needs hardware */
		codec = av.avcodec_find_decoder_by_name("libdav1d");
		break;
	}
	s = codec ? calloc(1, sizeof(*s)) : NULL;
	if (!s)
		return NULL;
	*why = "the software decoder does not start";
	s->frame = av.av_frame_alloc();
	s->next = av.av_frame_alloc();
	s->dec = av.avcodec_alloc_context3(codec);
	if (!s->frame || !s->next || !s->dec)
		goto fail;
	/* Each picture has to be there at once: threads only within one */
	s->dec->flags |= AV_CODEC_FLAG_LOW_DELAY;
	s->dec->thread_type = FF_THREAD_SLICE;
	s->dec->thread_count = 4;
	s->dec->opaque = s;
	if (fourcc == V4L2_PIX_FMT_H264)
		s->dec->get_buffer2 = keep_buffer;
	if (av.avcodec_open2(s->dec, codec, NULL) < 0)
		goto fail;
	return s;
fail:
	soft_close(s);
	return NULL;
}

void soft_close(struct soft *s)
{
	if (!s)
		return;
	av.avcodec_free_context(&s->dec);
	av.av_frame_free(&s->made);
	av.av_frame_free(&s->next);
	av.av_frame_free(&s->frame);
	free(s);
}

const struct AVFrame *soft_decode(struct soft *s, const uint8_t *data, size_t len)
{
	AVPacket *pkt = av.av_packet_alloc();
	bool kept = s->dec->get_buffer2 == keep_buffer, got = false;
	int r = -1;

	if (pkt && av.av_new_packet(pkt, (int)len) >= 0) {
		memcpy(pkt->data, data, len);
		r = av.avcodec_send_packet(s->dec, pkt);
	}
	av.av_packet_free(&pkt);
	while (av.avcodec_receive_frame(s->dec, s->next) >= 0) {
		if (!kept) {
			av.av_frame_unref(s->frame);
			av.av_frame_move_ref(s->frame, s->next);
			got = true;
		}
		av.av_frame_unref(s->next);
	}
	if (s->made) {
		av.av_frame_unref(s->frame);
		av.av_frame_move_ref(s->frame, s->made);
		av.av_frame_free(&s->made);
		got = true;
	}
	return r >= 0 && got ? s->frame : NULL;
}

/* The same for 10 bits, which are at the top of 16 in P010 */
static int soft_write10(const struct AVFrame *f, uint8_t *dst, uint32_t stride, uint32_t lines)
{
	uint32_t w = (f->width + 1) / 2, h = (f->height + 1) / 2, x, y;

	if (f->format != AV_PIX_FMT_YUV420P10LE || !f->data[2] || 4 * w > stride || 2 * h > lines)
		return -1;
	for (y = 0; y < (uint32_t)f->height; y++) {
		const uint16_t *in = (const uint16_t *)(f->data[0] + (ptrdiff_t)y * f->linesize[0]);
		uint16_t *o = (uint16_t *)(dst + (size_t)y * stride);

		for (x = 0; x < (uint32_t)f->width; x++)
			o[x] = in[x] << 6;
	}
	for (y = 0; y < h; y++) {
		const uint16_t *u = (const uint16_t *)(f->data[1] + (ptrdiff_t)y * f->linesize[1]);
		const uint16_t *v = (const uint16_t *)(f->data[2] + (ptrdiff_t)y * f->linesize[2]);
		uint16_t *o = (uint16_t *)(dst + (size_t)(lines + y) * stride);

		for (x = 0; x < w; x++) {
			o[2 * x] = u[x] << 6;
			o[2 * x + 1] = v[x] << 6;
		}
	}
	return 0;
}

int soft_write(const struct AVFrame *f, uint8_t *dst, uint32_t stride, uint32_t lines, bool ten)
{
	uint32_t w = (f->width + 1) / 2, h = (f->height + 1) / 2, x, y;

	if (ten)
		return soft_write10(f, dst, stride, lines);
	if ((f->format != AV_PIX_FMT_YUV420P && f->format != AV_PIX_FMT_YUVJ420P) || !f->data[2] ||
	    2 * w > stride || 2 * h > lines)
		return -1;
	for (y = 0; y < (uint32_t)f->height; y++)
		memcpy(dst + (size_t)y * stride, f->data[0] + (ptrdiff_t)y * f->linesize[0], f->width);
	for (y = 0; y < h; y++) {
		const uint8_t *u = f->data[1] + (ptrdiff_t)y * f->linesize[1], *v = f->data[2] + (ptrdiff_t)y * f->linesize[2];
		uint8_t *o = dst + (size_t)(lines + y) * stride;

		for (x = 0; x < w; x++) {
			o[2 * x] = u[x];
			o[2 * x + 1] = v[x];
		}
	}
	return 0;
}

#else

struct soft *soft_open(uint32_t fourcc, const char **why)
{
	(void)fourcc;
	*why = "built without libavcodec";
	return NULL;
}

void soft_close(struct soft *s)
{
	(void)s;
}

const struct AVFrame *soft_decode(struct soft *s, const uint8_t *data, size_t len)
{
	(void)s;
	(void)data;
	(void)len;
	return NULL;
}

int soft_write(const struct AVFrame *f, uint8_t *dst, uint32_t stride, uint32_t lines, bool ten)
{
	(void)f;
	(void)dst;
	(void)stride;
	(void)lines;
	(void)ten;
	return -1;
}

#endif
