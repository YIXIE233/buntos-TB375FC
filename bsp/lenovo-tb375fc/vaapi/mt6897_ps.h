/* SPDX-License-Identifier: MIT */
/* SPDX-FileCopyrightText: 2026 buntOS contributors */
/*
 * H.264 and HEVC parameter sets, written from what VA-API carries of them.
 * See mt6897_ps.c.
 */
#ifndef MT6897_PS_H
#define MT6897_PS_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <va/va.h>

/*
 * Every function below that writes puts whole NAL units with their start codes
 * into @out and returns the number of bytes. It returns 0 and says why in @why
 * when the stream uses something VA-API does not tell or the decoder does not
 * take, when a value is out of range, and when @out is too small.
 */

/* Room for any parameter set these functions write */
#define PS_MAX		4096
/* A slice of @len bytes can grow by this much when its header is written again */
#define PS_SLICE_GROW	512

struct ps_h264_slice {
	bool idr, intra;
	unsigned int pps_id;
	/* The default lengths of the reference lists, where the slice shows them, or -1 */
	int l0_default, l1_default;
};

bool ps_h264_slice(const VAPictureParameterBufferH264 *pic, const VASliceParameterBufferH264 *sp,
		   const uint8_t *nal, size_t len, struct ps_h264_slice *s, const char **why);
size_t ps_h264_sps(const VAPictureParameterBufferH264 *pic, VAProfile profile, const VAIQMatrixBufferH264 *iq,
		   unsigned int reorder, uint8_t *out, size_t cap, const char **why);
size_t ps_h264_pps(const VAPictureParameterBufferH264 *pic, const VAIQMatrixBufferH264 *iq, unsigned int pps_id,
		   unsigned int l0_default, unsigned int l1_default, uint8_t *out, size_t cap,
		   const char **why);

struct ps_hevc_slice {
	bool idr, irap, output;
	unsigned int pps_id;
};

size_t ps_hevc_slice(const VAPictureParameterBufferHEVC *pic, const uint8_t *nal, size_t len,
		     struct ps_hevc_slice *s, uint8_t *out, size_t cap, const char **why);
size_t ps_hevc_vps_sps(const VAPictureParameterBufferHEVC *pic, unsigned int reorder, uint8_t *out, size_t cap,
		       const char **why);
size_t ps_hevc_pps(const VAPictureParameterBufferHEVC *pic, const VAIQMatrixBufferHEVC *iq, unsigned int pps_id,
		   uint8_t *out, size_t cap, const char **why);

#endif
