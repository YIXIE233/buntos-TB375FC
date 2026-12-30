// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 buntOS contributors
/*
 * Makes any VA-API program do what Chromium does: export each surface before the
 * first picture, as soon as there is a context, and expect the frame there when vaEndPicture() comes back. Loaded
 * with LD_PRELOAD. Works with the real decoder and with mock-vdec.c.
 * After each picture the surface must still be the memory exported at the start,
 * and nothing may be written to it any more. AV1 tiles come behind their bytes.
 * EXPORT_AGAIN=1 does what follows a change of the stream with the same size: the
 * memory of a surface that is gone comes back as a new one.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <stdbool.h>
#include <stdint.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <linux/dma-buf.h>
#include <va/va.h>
#include <va/va_drmcommon.h>

#define REAL(name) ({ static __typeof__(name) *p_; if (!p_) p_ = dlsym(RTLD_NEXT, #name); p_; })
#define MAXS 256

static struct { VASurfaceID id; bool out; VADRMPRIMESurfaceDescriptor d; } made[MAXS];
static int contexts;
static VASurfaceID target;
static unsigned char type_of[65536];	/* of a buffer, by the end of its number */
static int av1;
static unsigned long pictures, late, moved, errors;

__attribute__((destructor)) static void at_end(void)
{
	if (pictures)
		fprintf(stderr, "export-first: %lu pictures, %lu late, %lu moved, %lu errors\n",
			pictures, late, moved, errors);
}

/* A surface that is gone, as a new one from its memory */
static VAStatus again(VADisplay dpy, VASurfaceID *id, const VADRMPRIMESurfaceDescriptor *d)
{
	uintptr_t fd = d->objects[0].fd;
	VASurfaceAttribExternalBuffers e = {
		.pixel_format = d->fourcc, .width = d->width, .height = d->height,
		.data_size = d->objects[0].size, .num_planes = 2, .num_buffers = 1, .buffers = &fd,
		.pitches = { d->layers[0].pitch[0], d->layers[1].pitch[0] },
		.offsets = { d->layers[0].offset[0], d->layers[1].offset[0] },
	};
	VASurfaceAttrib a[2] = {
		{ .type = VASurfaceAttribMemoryType, .flags = VA_SURFACE_ATTRIB_SETTABLE,
		  .value = { VAGenericValueTypeInteger, { .i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME } } },
		{ .type = VASurfaceAttribExternalBufferDescriptor, .flags = VA_SURFACE_ATTRIB_SETTABLE,
		  .value = { VAGenericValueTypePointer, { .p = &e } } },
	};
	VASurfaceID old = *id;
	VAStatus st;

	REAL(vaDestroySurfaces)(dpy, id, 1);
	st = REAL(vaCreateSurfaces)(dpy, d->fourcc == VA_FOURCC_P010 ? VA_RT_FORMAT_YUV420_10 : VA_RT_FORMAT_YUV420, d->width, d->height, id, 1, a, 2);
	if (st == VA_STATUS_SUCCESS && *id != old)
		abort();	/* the program knows it by the old number */
	return st;
}

static VAStatus export(VADisplay dpy, int k)
{
	VADRMPRIMESurfaceDescriptor *d = &made[k].d;
	VAStatus st;

	vaSyncSurface(dpy, made[k].id);
	st = vaExportSurfaceHandle(dpy, made[k].id, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
				   VA_EXPORT_SURFACE_READ_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS, d);
	if (st == VA_STATUS_SUCCESS && getenv("EXPORT_AGAIN"))
		st = again(dpy, &made[k].id, d);
	made[k].out = st == VA_STATUS_SUCCESS;
	if (!made[k].out)
		fprintf(stderr, "export-first: %s\n", vaErrorStr(st));
	return st;
}

VAStatus vaCreateContext(VADisplay dpy, VAConfigID config, int w, int h, int flag, VASurfaceID *ids, int num,
			 VAContextID *ctx)
{
	VAStatus st = REAL(vaCreateContext)(dpy, config, w, h, flag, ids, num, ctx);
	int k;

	contexts++;
	for (k = 0; st == VA_STATUS_SUCCESS && k < MAXS; k++)
		if (made[k].id && !made[k].out)
			st = export(dpy, k);
	return st;
}

VAStatus vaDestroyContext(VADisplay dpy, VAContextID ctx)
{
	contexts--;
	return REAL(vaDestroyContext)(dpy, ctx);
}

VAStatus vaCreateSurfaces(VADisplay dpy, unsigned int format, unsigned int w, unsigned int h, VASurfaceID *ids,
			  unsigned int num, VASurfaceAttrib *attribs, unsigned int n)
{
	VAStatus st = REAL(vaCreateSurfaces)(dpy, format, w, h, ids, num, attribs, n);
	unsigned int i, k;

	for (i = 0; st == VA_STATUS_SUCCESS && i < num; i++) {
		for (k = 0; k < MAXS && made[k].id; k++)
			;
		if (k == MAXS)
			abort();
		made[k].id = ids[i];
		made[k].out = false;
		if (contexts)
			st = export(dpy, k);
		ids[i] = made[k].id;
	}
	return st;
}

VAStatus vaDestroySurfaces(VADisplay dpy, VASurfaceID *ids, int num)
{
	int i, k;

	for (i = 0; i < num; i++)
		for (k = 0; k < MAXS; k++)
			if (made[k].id == ids[i]) {
				if (made[k].out)
					close(made[k].d.objects[0].fd);
				made[k].id = 0;
			}
	return REAL(vaDestroySurfaces)(dpy, ids, num);
}

VAStatus vaBeginPicture(VADisplay dpy, VAContextID ctx, VASurfaceID s)
{
	target = s;
	return REAL(vaBeginPicture)(dpy, ctx, s);
}

VAStatus vaCreateConfig(VADisplay dpy, VAProfile profile, VAEntrypoint entry, VAConfigAttrib *a, int n, VAConfigID *id)
{
	av1 = profile == VAProfileAV1Profile0;
	return REAL(vaCreateConfig)(dpy, profile, entry, a, n, id);
}

VAStatus vaCreateBuffer(VADisplay dpy, VAContextID ctx, VABufferType type, unsigned int size, unsigned int num,
			void *data, VABufferID *id)
{
	VAStatus st = REAL(vaCreateBuffer)(dpy, ctx, type, size, num, data, id);

	if (st == VA_STATUS_SUCCESS)
		type_of[*id % 65536] = type;
	if (av1 && type == VAPictureParameterBufferType && data) {
		const VADecPictureParameterBufferAV1 *p = data;

		if (p->film_grain_info.film_grain_info_fields.bits.apply_grain)
			target = p->current_display_picture;
	}
	return st;
}

VAStatus vaRenderPicture(VADisplay dpy, VAContextID ctx, VABufferID *ids, int num)
{
	int i;

	for (i = 0; av1 && i + 1 < num; i++)
		if (type_of[ids[i] % 65536] == VASliceParameterBufferType &&
		    type_of[ids[i + 1] % 65536] == VASliceDataBufferType) {
			VABufferID data = ids[i + 1];

			ids[i + 1] = ids[i];
			ids[i++] = data;
		}
	return REAL(vaRenderPicture)(dpy, ctx, ids, num);
}

/* What the exported memory of a surface holds now */
static uint64_t sum(VASurfaceID id)
{
	struct dma_buf_sync on = { DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ }, off = { DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ };
	uint64_t h = 1469598103934665603ull, *p;
	size_t i, n;
	int k, fd;

	for (k = 0; k < MAXS && (made[k].id != id || !made[k].out); k++)
		;
	if (k == MAXS)
		return 0;
	fd = made[k].d.objects[0].fd;
	n = made[k].d.objects[0].size;
	p = mmap(NULL, n, PROT_READ, MAP_SHARED, fd, 0);
	if (p == MAP_FAILED)
		return 0;
	ioctl(fd, DMA_BUF_IOCTL_SYNC, &on);
	for (i = 0; i < n / 8; i++)
		h = (h ^ p[i]) * 1099511628211ull;
	ioctl(fd, DMA_BUF_IOCTL_SYNC, &off);
	munmap(p, n);
	return h;
}

/* Whether the surface still is the memory it was exported as */
static int same(VADisplay dpy, VASurfaceID id)
{
	VADRMPRIMESurfaceDescriptor d;
	struct stat a, b;
	int k, r;

	for (k = 0; k < MAXS && (made[k].id != id || !made[k].out); k++)
		;
	if (k == MAXS || vaExportSurfaceHandle(dpy, id, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
					       VA_EXPORT_SURFACE_READ_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS,
					       &d) != VA_STATUS_SUCCESS)
		return 0;
	r = !fstat(d.objects[0].fd, &a) && !fstat(made[k].d.objects[0].fd, &b) && a.st_ino == b.st_ino &&
	    d.layers[0].pitch[0] == made[k].d.layers[0].pitch[0] && d.layers[1].offset[0] == made[k].d.layers[1].offset[0];
	close(d.objects[0].fd);
	return r;
}

VAStatus vaEndPicture(VADisplay dpy, VAContextID ctx)
{
	VAStatus st = REAL(vaEndPicture)(dpy, ctx);
	uint64_t now = sum(target);	/* before any other call */

	pictures++;
	if (st != VA_STATUS_SUCCESS)
		errors++;
	else if (vaSyncSurface(dpy, target) != VA_STATUS_SUCCESS || !now || now != sum(target))
		late++;
	else if (!same(dpy, target))
		moved++;
	return st;
}
