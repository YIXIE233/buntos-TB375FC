// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 buntOS contributors
/*
 * H.264 and HEVC parameter sets, written from what VA-API carries of them.
 *
 * An application parses the stream itself and hands a VA-API driver the
 * numbers it found and the bare slices. The decoder of the MT6897 parses the
 * stream too, so it needs the parameter sets back in front of the slices. The
 * idea, and the traps in it, are from va_mtkvcp_ps.c of vaapi-mtk-vcp
 * (MT6895-Mainline, MIT); the code here is written anew.
 *
 * Not everything in a parameter set comes through VA-API:
 *
 *   does not change a pixel, written with a value that fits
 *     both    level, tier, constraint flags, VUI, SEI, cropping (the
 *             application crops), the number of the sequence parameter set
 *     H.264   the profile, when the tools in use need a higher one
 *     HEVC    VPS, number of temporal layers (written as the most there can
 *             be, because a slice may belong to any of them)
 *   changes when a frame comes out
 *     both    the reorder depth, see below
 *   found in the slices
 *     both    the number of the picture parameter set
 *     H.264   the default lengths of the reference lists: a slice that does
 *             not override them has them
 *     HEVC    the short-term reference picture sets of the SPS. A slice names
 *             one by its index only. But VA-API lists the reference pictures
 *             in the decoder and how the picture uses them, which is the same
 *             set, so the SPS is written without sets and the header of the
 *             slice is written again with its own set in it.
 *   lost: the picture is refused
 *     H.264   the offsets of picture order count type 1; a second picture
 *             parameter set in one picture
 *     HEVC    long-term reference pictures that a slice names by their index
 *             in the SPS (the order of several of them is not known)
 *
 * The reorder depth. A decoder holds a frame back until as many frames wait as
 * the stream says can be out of order. An application asks for the frame of
 * the picture it has just sent, and sends nothing more until it gets it: with
 * the true depth both would wait for each other. VA-API does not tell the true
 * depth either. The sets say 0, so that a frame comes out as soon as it is
 * decoded. It then comes in the order of decoding, which is what VA-API wants:
 * the driver finds the surface by the timestamp and not by the order.
 */
#include <string.h>

#include "mt6897_ps.h"

#define MAX_W	4096
#define MAX_H	2176

/* Writing bits, with the bytes that keep start codes out of a NAL unit */

struct out {
	uint8_t *p;
	size_t cap, len;
	unsigned int cur, bits, zeros;
	bool full;
};

static void put_raw(struct out *o, unsigned int byte)
{
	if (o->len >= o->cap) {
		o->full = true;
		return;
	}
	o->p[o->len++] = byte;
}

static void put_byte(struct out *o, unsigned int byte)
{
	if (o->zeros >= 2 && byte <= 3) {
		put_raw(o, 3);
		o->zeros = 0;
	}
	put_raw(o, byte);
	o->zeros = byte ? 0 : o->zeros + 1;
}

static void put(struct out *o, uint32_t v, unsigned int n)
{
	while (n--) {
		o->cur = o->cur << 1 | ((v >> n) & 1);
		if (++o->bits == 8) {
			put_byte(o, o->cur);
			o->cur = 0;
			o->bits = 0;
		}
	}
}

static void put_ue(struct out *o, uint32_t v)
{
	uint64_t code = (uint64_t)v + 1;
	unsigned int n = 63 - __builtin_clzll(code);

	put(o, 0, n);
	put(o, 1, 1);
	put(o, (uint32_t)code, n);	/* without its leading one */
}

static void put_se(struct out *o, int32_t v)
{
	put_ue(o, v > 0 ? 2 * (uint32_t)v - 1 : 2 * (uint32_t)-(int64_t)v);
}

/* A one and zeros up to the next byte: ends a parameter set and the header of an HEVC slice */
static void put_align(struct out *o)
{
	put(o, 1, 1);
	while (o->bits)
		put(o, 0, 1);
}

static void put_start(struct out *o, const uint8_t *header, size_t len)
{
	put_raw(o, 0);
	put_raw(o, 0);
	put_raw(o, 0);
	put_raw(o, 1);
	while (len--)
		put_raw(o, *header++);
	o->zeros = 0;
}

static size_t done(const struct out *o, const char **why)
{
	if (o->full) {
		*why = "no room for the parameter sets";
		return 0;
	}
	return o->len;
}

/* Reading bits of a NAL unit, without those bytes. Past the end it reads zeros and says so */

struct in {
	const uint8_t *p;
	size_t len, pos;
	unsigned int bit, zeros;
	bool end;
};

static unsigned int get1(struct in *i)
{
	unsigned int v;

	if (!i->bit && i->zeros >= 2 && i->pos < i->len && i->p[i->pos] == 3) {
		i->pos++;
		i->zeros = 0;
	}
	if (i->pos >= i->len) {
		i->end = true;
		return 0;
	}
	v = i->p[i->pos] >> (7 - i->bit) & 1;
	if (++i->bit == 8) {
		i->zeros = i->p[i->pos] ? 0 : i->zeros + 1;
		i->bit = 0;
		i->pos++;
	}
	return v;
}

static uint32_t get(struct in *i, unsigned int n)
{
	uint32_t v = 0;

	while (n--)
		v = v << 1 | get1(i);
	return v;
}

static uint32_t get_ue(struct in *i)
{
	unsigned int n = 0;

	while (!get1(i)) {
		if (i->end || ++n > 31) {
			i->end = true;
			return 0;
		}
	}
	return (1u << n) - 1 + get(i, n);
}

static int32_t get_se(struct in *i)
{
	uint32_t v = get_ue(i);

	return v & 1 ? (int32_t)(v / 2) + 1 : -(int32_t)(v / 2);
}

/* The number of bits that hold any number below @n */
static unsigned int bits_for(uint32_t n)
{
	return n > 1 ? 32 - __builtin_clz(n - 1) : 0;
}

#define REFUSE(text) do { *why = (text); return 0; } while (0)

/* H.264 */

static const uint8_t zigzag4[16] = { 0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15 };
static const uint8_t zigzag8[64] = {
	 0,  1,  8, 16,  9,  2,  3, 10, 17, 24, 32, 25, 18, 11,  4,  5,
	12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13,  6,  7, 14, 21, 28,
	35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51,
	58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
};

/* The lists in use when no parameter set has any are all 16 */
static bool h264_flat(const VAPictureParameterBufferH264 *pic, const VAIQMatrixBufferH264 *iq)
{
	unsigned int i, k;

	if (!iq)
		return true;
	for (i = 0; i < 6; i++)
		for (k = 0; k < 16; k++)
			if (iq->ScalingList4x4[i][k] != 16)
				return false;
	for (i = 0; pic->pic_fields.bits.transform_8x8_mode_flag && i < 2; i++)
		for (k = 0; k < 64; k++)
			if (iq->ScalingList8x8[i][k] != 16)
				return false;
	return true;
}

/* The picture parameter set needs the part that only High has */
static bool h264_high(const VAPictureParameterBufferH264 *pic, const VAIQMatrixBufferH264 *iq)
{
	return pic->pic_fields.bits.transform_8x8_mode_flag || !h264_flat(pic, iq) ||
	       pic->second_chroma_qp_index_offset != pic->chroma_qp_index_offset;
}

/* The lowest level that has room for the picture and its reference frames */
static unsigned int h264_level(unsigned int w, unsigned int h, unsigned int refs)
{
	static const struct {
		unsigned int level, frame, dpb;	/* in macroblocks */
	} levels[] = {
		{ 30, 1620, 8100 }, { 31, 3600, 18000 }, { 32, 5120, 20480 }, { 40, 8192, 32768 },
		{ 42, 8704, 34816 }, { 50, 22080, 110400 },
	};
	unsigned int i;

	for (i = 0; i < sizeof(levels) / sizeof(levels[0]); i++)
		if (w * h <= levels[i].frame && w * w <= 8 * levels[i].frame &&
		    h * h <= 8 * levels[i].frame && w * h * refs <= levels[i].dpb)
			return levels[i].level;
	return 51;
}

size_t ps_h264_sps(const VAPictureParameterBufferH264 *pic, VAProfile profile, const VAIQMatrixBufferH264 *iq,
		   unsigned int reorder, uint8_t *out, size_t cap, const char **why)
{
	static const uint8_t header[] = { 0x67 };
	unsigned int w = pic->picture_width_in_mbs_minus1 + 1u, h = pic->picture_height_in_mbs_minus1 + 1u;
	unsigned int frames = pic->num_ref_frames ? pic->num_ref_frames : 1;
	bool high = profile == VAProfileH264High || h264_high(pic, iq);
	struct out o = { .p = out, .cap = cap };

	if (pic->seq_fields.bits.chroma_format_idc != 1 || pic->bit_depth_luma_minus8 ||
	    pic->bit_depth_chroma_minus8 || pic->seq_fields.bits.residual_colour_transform_flag)
		REFUSE("H.264 that is not 4:2:0 with 8 bits");
	if (!pic->seq_fields.bits.frame_mbs_only_flag || pic->pic_fields.bits.field_pic_flag)
		REFUSE("interlaced H.264");
	if (pic->seq_fields.bits.pic_order_cnt_type == 1)
		REFUSE("H.264 with picture order count type 1: VA-API does not carry its offsets");
	if (w * 16 > MAX_W || h * 16 > MAX_H || pic->num_ref_frames > 16 ||
	    pic->seq_fields.bits.pic_order_cnt_type > 2 || pic->seq_fields.bits.log2_max_frame_num_minus4 > 12 ||
	    pic->seq_fields.bits.log2_max_pic_order_cnt_lsb_minus4 > 12)
		REFUSE("an H.264 sequence out of range");

	put_start(&o, header, sizeof(header));
	if (high)
		put(&o, 100 << 8, 16);
	else if (profile == VAProfileH264Main)
		put(&o, 77 << 8 | 0x40, 16);
	else
		put(&o, 66 << 8 | 0xc0, 16);
	put(&o, h264_level(w, h, frames), 8);
	put_ue(&o, 0);			/* seq_parameter_set_id */
	if (high) {
		put_ue(&o, 1);		/* chroma_format_idc */
		put_ue(&o, 0);		/* bit depth of luma, of chroma */
		put_ue(&o, 0);
		put(&o, 0, 1);		/* qpprime_y_zero_transform_bypass_flag */
		put(&o, 0, 1);		/* no scaling lists here: the PPS has them */
	}
	put_ue(&o, pic->seq_fields.bits.log2_max_frame_num_minus4);
	put_ue(&o, pic->seq_fields.bits.pic_order_cnt_type);
	if (!pic->seq_fields.bits.pic_order_cnt_type)
		put_ue(&o, pic->seq_fields.bits.log2_max_pic_order_cnt_lsb_minus4);
	put_ue(&o, pic->num_ref_frames);
	put(&o, pic->seq_fields.bits.gaps_in_frame_num_value_allowed_flag, 1);
	put_ue(&o, w - 1);
	put_ue(&o, h - 1);
	put(&o, 1, 1);			/* frame_mbs_only_flag */
	put(&o, pic->seq_fields.bits.direct_8x8_inference_flag, 1);
	put(&o, 0, 1);			/* frame_cropping_flag */
	put(&o, 1, 1);			/* vui_parameters_present_flag */
	put(&o, 0, 8);			/* aspect ratio, overscan, signal type, chroma, timing, two HRDs, pic_struct */
	put(&o, 1, 1);			/* bitstream_restriction_flag */
	put(&o, 1, 1);			/* motion_vectors_over_pic_boundaries_flag */
	put_ue(&o, 0);			/* no limit on the bytes of a picture, the bits of a macroblock */
	put_ue(&o, 0);
	put_ue(&o, 15);			/* nor on motion vectors */
	put_ue(&o, 15);
	put_ue(&o, reorder < frames ? reorder : frames);
	put_ue(&o, frames);		/* max_dec_frame_buffering */
	put_align(&o);
	return done(&o, why);
}

/* Every list is written out. No entry may be 0: that would mean "as the default list" */
static bool put_h264_list(struct out *o, const uint8_t *list, const uint8_t *scan, unsigned int n)
{
	int last = 8;
	unsigned int i;

	put(o, 1, 1);			/* pic_scaling_list_present_flag */
	for (i = 0; i < n; i++) {
		int v = list[scan[i]];

		if (!v)
			return false;
		put_se(o, (int8_t)(v - last));
		last = v;
	}
	return true;
}

size_t ps_h264_pps(const VAPictureParameterBufferH264 *pic, const VAIQMatrixBufferH264 *iq, unsigned int pps_id,
		   unsigned int l0_default, unsigned int l1_default, uint8_t *out, size_t cap,
		   const char **why)
{
	static const uint8_t header[] = { 0x68 };
	struct out o = { .p = out, .cap = cap };
	unsigned int i;

	if (pps_id > 255 || l0_default > 31 || l1_default > 31 || pic->pic_fields.bits.weighted_bipred_idc > 2 ||
	    pic->pic_init_qp_minus26 < -26 || pic->pic_init_qp_minus26 > 25 ||
	    pic->pic_init_qs_minus26 < -26 || pic->pic_init_qs_minus26 > 25 ||
	    pic->chroma_qp_index_offset < -12 || pic->chroma_qp_index_offset > 12 ||
	    pic->second_chroma_qp_index_offset < -12 || pic->second_chroma_qp_index_offset > 12)
		REFUSE("an H.264 picture parameter set out of range");

	put_start(&o, header, sizeof(header));
	put_ue(&o, pps_id);
	put_ue(&o, 0);			/* seq_parameter_set_id */
	put(&o, pic->pic_fields.bits.entropy_coding_mode_flag, 1);
	put(&o, pic->pic_fields.bits.pic_order_present_flag, 1);
	put_ue(&o, 0);			/* num_slice_groups_minus1: the profiles have no more */
	put_ue(&o, l0_default);
	put_ue(&o, l1_default);
	put(&o, pic->pic_fields.bits.weighted_pred_flag, 1);
	put(&o, pic->pic_fields.bits.weighted_bipred_idc, 2);
	put_se(&o, pic->pic_init_qp_minus26);
	put_se(&o, pic->pic_init_qs_minus26);
	put_se(&o, pic->chroma_qp_index_offset);
	put(&o, pic->pic_fields.bits.deblocking_filter_control_present_flag, 1);
	put(&o, pic->pic_fields.bits.constrained_intra_pred_flag, 1);
	put(&o, pic->pic_fields.bits.redundant_pic_cnt_present_flag, 1);
	if (h264_high(pic, iq)) {
		bool lists = !h264_flat(pic, iq), ok = true;

		put(&o, pic->pic_fields.bits.transform_8x8_mode_flag, 1);
		put(&o, lists, 1);
		for (i = 0; lists && i < 6; i++)
			ok &= put_h264_list(&o, iq->ScalingList4x4[i], zigzag4, 16);
		for (i = 0; lists && pic->pic_fields.bits.transform_8x8_mode_flag && i < 2; i++)
			ok &= put_h264_list(&o, iq->ScalingList8x8[i], zigzag8, 64);
		if (!ok)
			REFUSE("a zero in an H.264 scaling list");
		put_se(&o, pic->second_chroma_qp_index_offset);
	}
	put_align(&o);
	return done(&o, why);
}

/* The header of a slice as far as the lengths of its reference lists */
bool ps_h264_slice(const VAPictureParameterBufferH264 *pic, const VASliceParameterBufferH264 *sp,
		   const uint8_t *nal, size_t len, struct ps_h264_slice *s, const char **why)
{
	struct in i = { .p = nal, .len = len, .pos = 1 };
	unsigned int nut, type;

	memset(s, 0, sizeof(*s));
	s->l0_default = -1;
	s->l1_default = -1;
	nut = len ? nal[0] & 0x9f : 0;
	if (nut != 1 && nut != 5)
		REFUSE("an H.264 NAL unit that is not a slice of the profiles");
	s->idr = nut == 5;
	get_ue(&i);			/* first_mb_in_slice */
	type = get_ue(&i) % 5;		/* P, B, I, SP, SI */
	s->pps_id = get_ue(&i);
	if (type > 2)
		REFUSE("an H.264 slice of the Extended profile");
	s->intra = type == 2;
	get(&i, pic->seq_fields.bits.log2_max_frame_num_minus4 + 4);
	/* No field_pic_flag: interlaced streams are refused */
	if (s->idr)
		get_ue(&i);		/* idr_pic_id */
	if (!pic->seq_fields.bits.pic_order_cnt_type) {
		get(&i, pic->seq_fields.bits.log2_max_pic_order_cnt_lsb_minus4 + 4);
		if (pic->pic_fields.bits.pic_order_present_flag)
			get_se(&i);	/* delta_pic_order_cnt_bottom */
	}
	if (pic->pic_fields.bits.redundant_pic_cnt_present_flag && get_ue(&i))
		REFUSE("a redundant H.264 slice");
	if (type == 1)
		get1(&i);		/* direct_spatial_mv_pred_flag */
	if (type != 2 && !get1(&i)) {	/* num_ref_idx_active_override_flag */
		s->l0_default = sp->num_ref_idx_l0_active_minus1;
		if (type == 1)
			s->l1_default = sp->num_ref_idx_l1_active_minus1;
	}
	if (i.end || s->pps_id > 255)
		REFUSE("a broken H.264 slice header");
	return true;
}

/* HEVC */

#define HEVC_LAYERS	7	/* temporal layers: the most there can be */
#define HEVC_BLA	16
#define HEVC_IDR	19	/* and 20 */
#define HEVC_CRA	21

static unsigned int hevc_ctb_log2(const VAPictureParameterBufferHEVC *pic)
{
	return pic->log2_min_luma_coding_block_size_minus3 + 3 + pic->log2_diff_max_min_luma_coding_block_size;
}

/* The values every reader and writer below counts on */
static bool hevc_check(const VAPictureParameterBufferHEVC *pic, const char **why)
{
	unsigned int w = pic->pic_width_in_luma_samples, h = pic->pic_height_in_luma_samples;
	unsigned int min_cb = pic->log2_min_luma_coding_block_size_minus3 + 3u;
	unsigned int min_tb = pic->log2_min_transform_block_size_minus2 + 2u;
	unsigned int min_pcm = pic->log2_min_pcm_luma_coding_block_size_minus3 + 3u, ctb, max_tb;

	if (pic->pic_fields.bits.chroma_format_idc != 1 || pic->pic_fields.bits.separate_colour_plane_flag ||
	    pic->bit_depth_luma_minus8 != pic->bit_depth_chroma_minus8 ||
	    (pic->bit_depth_luma_minus8 && pic->bit_depth_luma_minus8 != 2))
		REFUSE("HEVC that is not 4:2:0 with 8 or 10 bits");
	if (min_cb > 6 || pic->log2_diff_max_min_luma_coding_block_size > 3 || min_tb > 5 ||
	    pic->log2_diff_max_min_transform_block_size > 3)
		REFUSE("HEVC block sizes out of range");
	ctb = hevc_ctb_log2(pic);
	max_tb = min_tb + pic->log2_diff_max_min_transform_block_size;
	if (ctb < 4 || ctb > 6 || min_tb >= min_cb || max_tb > 5 || max_tb > ctb ||
	    pic->max_transform_hierarchy_depth_inter > ctb - min_tb ||
	    pic->max_transform_hierarchy_depth_intra > ctb - min_tb)
		REFUSE("HEVC block sizes out of range");
	if (!w || !h || w > MAX_W || h > MAX_H || w % (1u << min_cb) || h % (1u << min_cb))
		REFUSE("an HEVC picture size out of range");
	if (pic->pic_fields.bits.pcm_enabled_flag &&
	    (pic->pcm_sample_bit_depth_luma_minus1 > pic->bit_depth_luma_minus8 + 7 ||
	     pic->pcm_sample_bit_depth_chroma_minus1 > pic->bit_depth_chroma_minus8 + 7 ||
	     min_pcm > 5 || pic->log2_diff_max_min_pcm_luma_coding_block_size > 5 - min_pcm))
		REFUSE("HEVC PCM blocks out of range");
	if (pic->sps_max_dec_pic_buffering_minus1 > 15 || pic->log2_max_pic_order_cnt_lsb_minus4 > 12 ||
	    pic->num_short_term_ref_pic_sets > 64 || pic->num_long_term_ref_pic_sps > 32 ||
	    pic->num_ref_idx_l0_default_active_minus1 > 14 || pic->num_ref_idx_l1_default_active_minus1 > 14 ||
	    pic->num_extra_slice_header_bits > 7)
		REFUSE("HEVC reference picture numbers out of range");
	return true;
}

static void put_hevc_profile(struct out *o, bool ten, unsigned int level)
{
	unsigned int i;

	put(o, ten ? 2 : 1, 8);		/* profile space 0, Main tier, profile Main 10 or Main */
	put(o, (ten ? 1u : 3u) << 29, 32);	/* compatible with Main 10, and with Main */
	put(o, 9, 4);			/* progressive, not interlaced, not packed: no; frames only */
	put(o, 0, 32);
	put(o, 0, 12);
	put(o, level, 8);
	for (i = 1; i < HEVC_LAYERS; i++)
		put(o, 0, 2);		/* nothing of its own for a lower layer */
	for (i = HEVC_LAYERS - 1; i < 8; i++)
		put(o, 0, 2);
}

/* The lowest level that has room for the picture and its reference frames */
static unsigned int hevc_level(uint32_t samples, unsigned int frames)
{
	static const struct {
		unsigned int level, samples;
	} levels[] = { { 90, 552960 }, { 93, 983040 }, { 120, 2228224 }, { 150, 8912896 } };
	unsigned int i;

	for (i = 0; i < sizeof(levels) / sizeof(levels[0]); i++) {
		unsigned int max = levels[i].samples;

		if (samples <= max &&
		    frames <= (samples <= max / 4 ? 16 : samples <= max / 2 ? 12 : samples <= max / 4 * 3 ? 8 : 6))
			return levels[i].level;
	}
	return 153;
}

/* The same for every temporal layer: frames in the decoder, reorder depth, no limit on latency */
static void put_hevc_order(struct out *o, const VAPictureParameterBufferHEVC *pic, unsigned int reorder)
{
	unsigned int max = pic->sps_max_dec_pic_buffering_minus1, i;

	put(o, 1, 1);			/* sub_layer_ordering_info_present_flag */
	for (i = 0; i < HEVC_LAYERS; i++) {
		put_ue(o, max);
		put_ue(o, reorder < max ? reorder : max);
		put_ue(o, 0);
	}
}

size_t ps_hevc_vps_sps(const VAPictureParameterBufferHEVC *pic, unsigned int reorder, uint8_t *out, size_t cap,
		       const char **why)
{
	static const uint8_t vps[] = { 32 << 1, 1 }, sps[] = { 33 << 1, 1 };
	unsigned int w = pic->pic_width_in_luma_samples, h = pic->pic_height_in_luma_samples, level;
	struct out o = { .p = out, .cap = cap };

	if (!hevc_check(pic, why))
		return 0;
	level = hevc_level(w * h, pic->sps_max_dec_pic_buffering_minus1 + 1u);

	put_start(&o, vps, sizeof(vps));
	put(&o, 0, 4);			/* vps_video_parameter_set_id */
	put(&o, 3, 2);			/* the base layer is there, in this stream */
	put(&o, 0, 6);			/* vps_max_layers_minus1 */
	put(&o, HEVC_LAYERS - 1, 3);
	put(&o, 0, 1);			/* vps_temporal_id_nesting_flag */
	put(&o, 0xffff, 16);
	put_hevc_profile(&o, pic->bit_depth_luma_minus8, level);
	put_hevc_order(&o, pic, reorder);
	put(&o, 0, 6);			/* vps_max_layer_id */
	put_ue(&o, 0);			/* vps_num_layer_sets_minus1 */
	put(&o, 0, 1);			/* vps_timing_info_present_flag */
	put(&o, 0, 1);			/* vps_extension_flag */
	put_align(&o);

	put_start(&o, sps, sizeof(sps));
	put(&o, 0, 4);			/* sps_video_parameter_set_id */
	put(&o, HEVC_LAYERS - 1, 3);
	put(&o, 0, 1);			/* sps_temporal_id_nesting_flag */
	put_hevc_profile(&o, pic->bit_depth_luma_minus8, level);
	put_ue(&o, 0);			/* sps_seq_parameter_set_id */
	put_ue(&o, 1);			/* chroma_format_idc */
	put_ue(&o, w);
	put_ue(&o, h);
	put(&o, 0, 1);			/* conformance_window_flag */
	put_ue(&o, pic->bit_depth_luma_minus8);
	put_ue(&o, pic->bit_depth_chroma_minus8);
	put_ue(&o, pic->log2_max_pic_order_cnt_lsb_minus4);
	put_hevc_order(&o, pic, reorder);
	put_ue(&o, pic->log2_min_luma_coding_block_size_minus3);
	put_ue(&o, pic->log2_diff_max_min_luma_coding_block_size);
	put_ue(&o, pic->log2_min_transform_block_size_minus2);
	put_ue(&o, pic->log2_diff_max_min_transform_block_size);
	put_ue(&o, pic->max_transform_hierarchy_depth_inter);
	put_ue(&o, pic->max_transform_hierarchy_depth_intra);
	put(&o, pic->pic_fields.bits.scaling_list_enabled_flag, 1);
	if (pic->pic_fields.bits.scaling_list_enabled_flag)
		put(&o, 0, 1);		/* no lists here: the PPS has them */
	put(&o, pic->pic_fields.bits.amp_enabled_flag, 1);
	put(&o, pic->slice_parsing_fields.bits.sample_adaptive_offset_enabled_flag, 1);
	put(&o, pic->pic_fields.bits.pcm_enabled_flag, 1);
	if (pic->pic_fields.bits.pcm_enabled_flag) {
		put(&o, pic->pcm_sample_bit_depth_luma_minus1, 4);
		put(&o, pic->pcm_sample_bit_depth_chroma_minus1, 4);
		put_ue(&o, pic->log2_min_pcm_luma_coding_block_size_minus3);
		put_ue(&o, pic->log2_diff_max_min_pcm_luma_coding_block_size);
		put(&o, pic->pic_fields.bits.pcm_loop_filter_disabled_flag, 1);
	}
	put_ue(&o, 0);			/* no short-term sets: the slices have them */
	put(&o, pic->slice_parsing_fields.bits.long_term_ref_pics_present_flag, 1);
	if (pic->slice_parsing_fields.bits.long_term_ref_pics_present_flag)
		put_ue(&o, 0);		/* num_long_term_ref_pics_sps */
	put(&o, pic->slice_parsing_fields.bits.sps_temporal_mvp_enabled_flag, 1);
	put(&o, pic->pic_fields.bits.strong_intra_smoothing_enabled_flag, 1);
	put(&o, 0, 1);			/* vui_parameters_present_flag */
	put(&o, 0, 1);			/* sps_extension_present_flag */
	put_align(&o);
	return done(&o, why);
}

/* A list of 4x4 or 8x8 entries in diagonal order; larger blocks have an entry for the first coefficient */
static bool put_hevc_list(struct out *o, const uint8_t *list, unsigned int side, int dc)
{
	unsigned int d, x;
	int last = 8;

	put(o, 1, 1);			/* scaling_list_pred_mode_flag: written out */
	if (dc >= 0) {
		if (!dc)
			return false;
		put_se(o, dc - 8);
		last = dc;
	}
	for (d = 0; d < 2 * side - 1; d++) {
		for (x = d < side ? 0 : d - side + 1; x <= d && x < side; x++) {
			int v = list[(d - x) * side + x];

			if (!v)
				return false;
			put_se(o, (int8_t)(v - last));
			last = v;
		}
	}
	return true;
}

size_t ps_hevc_pps(const VAPictureParameterBufferHEVC *pic, const VAIQMatrixBufferHEVC *iq, unsigned int pps_id,
		   uint8_t *out, size_t cap, const char **why)
{
	static const uint8_t header[] = { 34 << 1, 1 };
	struct out o = { .p = out, .cap = cap };
	unsigned int ctb, cols, rows, i, sum;
	bool deblocking, ok = true;

	if (!hevc_check(pic, why))
		return 0;
	ctb = hevc_ctb_log2(pic);
	cols = (pic->pic_width_in_luma_samples + (1u << ctb) - 1) >> ctb;
	rows = (pic->pic_height_in_luma_samples + (1u << ctb) - 1) >> ctb;
	if (pps_id > 63 || pic->init_qp_minus26 < -26 || pic->init_qp_minus26 > 25 ||
	    (pic->pic_fields.bits.cu_qp_delta_enabled_flag &&
	     pic->diff_cu_qp_delta_depth > pic->log2_diff_max_min_luma_coding_block_size) ||
	    pic->pps_cb_qp_offset < -12 || pic->pps_cb_qp_offset > 12 ||
	    pic->pps_cr_qp_offset < -12 || pic->pps_cr_qp_offset > 12 ||
	    pic->pps_beta_offset_div2 < -6 || pic->pps_beta_offset_div2 > 6 ||
	    pic->pps_tc_offset_div2 < -6 || pic->pps_tc_offset_div2 > 6 ||
	    pic->log2_parallel_merge_level_minus2 + 2u > ctb)
		REFUSE("an HEVC picture parameter set out of range");
	if (pic->pic_fields.bits.scaling_list_enabled_flag && !iq)
		REFUSE("HEVC scaling lists that the application did not send");

	put_start(&o, header, sizeof(header));
	put_ue(&o, pps_id);
	put_ue(&o, 0);			/* pps_seq_parameter_set_id */
	put(&o, pic->slice_parsing_fields.bits.dependent_slice_segments_enabled_flag, 1);
	put(&o, pic->slice_parsing_fields.bits.output_flag_present_flag, 1);
	put(&o, pic->num_extra_slice_header_bits, 3);
	put(&o, pic->pic_fields.bits.sign_data_hiding_enabled_flag, 1);
	put(&o, pic->slice_parsing_fields.bits.cabac_init_present_flag, 1);
	put_ue(&o, pic->num_ref_idx_l0_default_active_minus1);
	put_ue(&o, pic->num_ref_idx_l1_default_active_minus1);
	put_se(&o, pic->init_qp_minus26);
	put(&o, pic->pic_fields.bits.constrained_intra_pred_flag, 1);
	put(&o, pic->pic_fields.bits.transform_skip_enabled_flag, 1);
	put(&o, pic->pic_fields.bits.cu_qp_delta_enabled_flag, 1);
	if (pic->pic_fields.bits.cu_qp_delta_enabled_flag)
		put_ue(&o, pic->diff_cu_qp_delta_depth);
	put_se(&o, pic->pps_cb_qp_offset);
	put_se(&o, pic->pps_cr_qp_offset);
	put(&o, pic->slice_parsing_fields.bits.pps_slice_chroma_qp_offsets_present_flag, 1);
	put(&o, pic->pic_fields.bits.weighted_pred_flag, 1);
	put(&o, pic->pic_fields.bits.weighted_bipred_flag, 1);
	put(&o, pic->pic_fields.bits.transquant_bypass_enabled_flag, 1);
	put(&o, pic->pic_fields.bits.tiles_enabled_flag, 1);
	put(&o, pic->pic_fields.bits.entropy_coding_sync_enabled_flag, 1);
	if (pic->pic_fields.bits.tiles_enabled_flag) {
		unsigned int nc = pic->num_tile_columns_minus1, nr = pic->num_tile_rows_minus1;

		if (nc > 19 || nr > 21 || nc >= cols || nr >= rows)
			REFUSE("HEVC tiles out of range");
		put_ue(&o, nc);
		put_ue(&o, nr);
		put(&o, 0, 1);		/* uniform_spacing_flag: every size is written out */
		for (i = 0, sum = 0; i < nc; i++) {
			sum += pic->column_width_minus1[i] + 1u;
			put_ue(&o, pic->column_width_minus1[i]);
		}
		ok &= sum < cols;
		for (i = 0, sum = 0; i < nr; i++) {
			sum += pic->row_height_minus1[i] + 1u;
			put_ue(&o, pic->row_height_minus1[i]);
		}
		if (!ok || sum >= rows)
			REFUSE("HEVC tiles out of range");
		put(&o, pic->pic_fields.bits.loop_filter_across_tiles_enabled_flag, 1);
	}
	put(&o, pic->pic_fields.bits.pps_loop_filter_across_slices_enabled_flag, 1);
	deblocking = pic->slice_parsing_fields.bits.deblocking_filter_override_enabled_flag ||
		     pic->slice_parsing_fields.bits.pps_disable_deblocking_filter_flag ||
		     pic->pps_beta_offset_div2 || pic->pps_tc_offset_div2;
	put(&o, deblocking, 1);
	if (deblocking) {
		put(&o, pic->slice_parsing_fields.bits.deblocking_filter_override_enabled_flag, 1);
		put(&o, pic->slice_parsing_fields.bits.pps_disable_deblocking_filter_flag, 1);
		if (!pic->slice_parsing_fields.bits.pps_disable_deblocking_filter_flag) {
			put_se(&o, pic->pps_beta_offset_div2);
			put_se(&o, pic->pps_tc_offset_div2);
		}
	}
	put(&o, pic->pic_fields.bits.scaling_list_enabled_flag, 1);
	if (pic->pic_fields.bits.scaling_list_enabled_flag) {
		for (i = 0; i < 6; i++)
			ok &= put_hevc_list(&o, iq->ScalingList4x4[i], 4, -1);
		for (i = 0; i < 6; i++)
			ok &= put_hevc_list(&o, iq->ScalingList8x8[i], 8, -1);
		for (i = 0; i < 6; i++)
			ok &= put_hevc_list(&o, iq->ScalingList16x16[i], 8, iq->ScalingListDC16x16[i]);
		for (i = 0; i < 2; i++)
			ok &= put_hevc_list(&o, iq->ScalingList32x32[i], 8, iq->ScalingListDC32x32[i]);
		if (!ok)
			REFUSE("a zero in an HEVC scaling list");
	}
	put(&o, pic->slice_parsing_fields.bits.lists_modification_present_flag, 1);
	put_ue(&o, pic->log2_parallel_merge_level_minus2);
	put(&o, pic->slice_parsing_fields.bits.slice_segment_header_extension_present_flag, 1);
	put(&o, 0, 1);			/* pps_extension_present_flag */
	put_align(&o);
	return done(&o, why);
}

/* The short-term reference picture set of a picture */
struct hevc_rps {
	unsigned int before, after, used;
	struct {
		int32_t delta;		/* how far away, always above 0 */
		bool used;
	} ref[2][15];
};

/*
 * It comes from the list of reference pictures: at this point the decoder of
 * the application has dropped every picture that is not in the set.
 */
static bool hevc_rps(const VAPictureParameterBufferHEVC *pic, struct hevc_rps *r, const char **why)
{
	unsigned int i;

	memset(r, 0, sizeof(*r));
	for (i = 0; i < 15; i++) {
		const VAPictureHEVC *p = &pic->ReferenceFrames[i];
		int64_t delta = (int64_t)p->pic_order_cnt - pic->CurrPic.pic_order_cnt;
		unsigned int side = delta > 0, k, *n = side ? &r->after : &r->before;
		bool used = p->flags & (VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE | VA_PICTURE_HEVC_RPS_ST_CURR_AFTER);

		if (p->flags & (VA_PICTURE_HEVC_INVALID | VA_PICTURE_HEVC_LONG_TERM_REFERENCE))
			continue;
		if (delta < 0)
			delta = -delta;
		if (!delta || delta > 32768)
			REFUSE("an HEVC reference picture out of range");
		/* The nearest first */
		for (k = *n; k && r->ref[side][k - 1].delta > delta; k--)
			r->ref[side][k] = r->ref[side][k - 1];
		if (k && r->ref[side][k - 1].delta == delta)
			REFUSE("two HEVC reference pictures with the same number");
		r->ref[side][k].delta = delta;
		r->ref[side][k].used = used;
		++*n;
		r->used += used;
	}
	return true;
}

static void put_hevc_rps(struct out *o, const struct hevc_rps *r)
{
	unsigned int side, i;

	put(o, 0, 1);			/* short_term_ref_pic_set_sps_flag */
	put_ue(o, r->before);
	put_ue(o, r->after);
	for (side = 0; side < 2; side++) {
		int32_t last = 0;

		for (i = 0; i < (side ? r->after : r->before); i++) {
			put_ue(o, r->ref[side][i].delta - last - 1);
			put(o, r->ref[side][i].used, 1);
			last = r->ref[side][i].delta;
		}
	}
}

/* The set in a slice header, only to get past it */
static bool skip_hevc_rps(struct in *i, const VAPictureParameterBufferHEVC *pic, const char **why)
{
	uint32_t n;

	if (get1(i)) {			/* short_term_ref_pic_set_sps_flag */
		get(i, bits_for(pic->num_short_term_ref_pic_sets));
		return true;
	}
	if (pic->st_rps_bits) {
		/* It may build on a set of the SPS: only the application knows how long it is */
		if (pic->st_rps_bits > 8 * i->len)
			REFUSE("a broken HEVC slice header");
		for (n = pic->st_rps_bits; n; n--)
			get1(i);
		return true;
	}
	if (pic->num_short_term_ref_pic_sets && get1(i))
		REFUSE("an HEVC reference picture set of unknown length");
	n = get_ue(i);
	if (n <= 16)
		n += get_ue(i);
	if (i->end || n > 16)
		REFUSE("a broken HEVC slice header");
	while (n--) {
		get_ue(i);
		get1(i);
	}
	return true;
}

static void skip_hevc_weights(struct in *i, const unsigned int *active, unsigned int lists)
{
	unsigned int l, k, c;
	uint32_t luma, chroma;

	get_ue(i);			/* luma_log2_weight_denom */
	get_se(i);			/* delta_chroma_log2_weight_denom */
	for (l = 0; l < lists; l++) {
		luma = get(i, active[l]);
		chroma = get(i, active[l]);
		for (k = active[l]; k--;) {
			for (c = 0; c < (luma >> k & 1) * 2 + (chroma >> k & 1) * 4; c++)
				get_se(i);
		}
	}
}

/*
 * One slice, with its start code, for a sequence parameter set that has no
 * reference picture sets. Where the original one had some, the header of the
 * slice names one of them or builds on one: such a header is written again
 * with the set itself. It is read to its end for that, because its length
 * changes and the data after it starts at a full byte.
 */
size_t ps_hevc_slice(const VAPictureParameterBufferHEVC *pic, const uint8_t *nal, size_t len,
		     struct ps_hevc_slice *s, uint8_t *out, size_t cap, const char **why)
{
	struct in i = { .p = nal, .len = len, .pos = 2 }, from;
	struct out o = { .p = out, .cap = cap };
	unsigned int nut, type, n, k, ctb, total, active[2];
	bool first, dependent = false, mvp = false, sao = false, unfiltered, again;
	struct hevc_rps rps;

	memset(s, 0, sizeof(*s));
	if (!hevc_check(pic, why))
		return 0;
	if (len < 4 || nal[0] & 0x81 || nal[1] >> 3 || !(nal[1] & 7))
		REFUSE("an HEVC NAL unit of another layer");
	nut = nal[0] >> 1;
	if (nut > HEVC_CRA || (nut > 9 && nut < HEVC_BLA))
		REFUSE("an HEVC NAL unit that is not a slice");
	s->irap = nut >= HEVC_BLA;
	s->idr = nut == HEVC_IDR || nut == HEVC_IDR + 1;
	s->output = true;
	put_start(&o, nal, 2);
	from = i;

	first = get1(&i);
	if (s->irap)
		get1(&i);		/* no_output_of_prior_pics_flag */
	s->pps_id = get_ue(&i);
	if (!first) {
		if (pic->slice_parsing_fields.bits.dependent_slice_segments_enabled_flag)
			dependent = get1(&i);
		ctb = hevc_ctb_log2(pic);
		get(&i, bits_for(((pic->pic_width_in_luma_samples + (1u << ctb) - 1) >> ctb) *
				 ((pic->pic_height_in_luma_samples + (1u << ctb) - 1) >> ctb)));
	}
	type = 2;
	if (!dependent) {
		get(&i, pic->num_extra_slice_header_bits);
		type = get_ue(&i);	/* B, P, I */
		if (pic->slice_parsing_fields.bits.output_flag_present_flag)
			s->output = get1(&i);
	}
	if (i.end || s->pps_id > 63 || type > 2)
		REFUSE("a broken HEVC slice header");
	again = !dependent && !s->idr && (pic->num_short_term_ref_pic_sets || pic->num_long_term_ref_pic_sps);
	if (!again) {
		if (o.full || cap - o.len < len - 2)
			REFUSE("no room for the slice");
		memcpy(out + o.len, nal + 2, len - 2);
		return o.len + len - 2;
	}

	/* Up to the set as it was, then the set */
	get(&i, pic->log2_max_pic_order_cnt_lsb_minus4 + 4);
	while (from.pos != i.pos || from.bit != i.bit)
		put(&o, get1(&from), 1);
	if (!hevc_rps(pic, &rps, why) || !skip_hevc_rps(&i, pic, why))
		return 0;
	put_hevc_rps(&o, &rps);
	total = rps.used;
	if (pic->slice_parsing_fields.bits.long_term_ref_pics_present_flag) {
		if (pic->num_long_term_ref_pic_sps && get_ue(&i))
			REFUSE("an HEVC long-term reference picture that only the SPS describes");
		from = i;
		n = get_ue(&i);
		if (n > 16)
			REFUSE("a broken HEVC slice header");
		while (n--) {
			get(&i, pic->log2_max_pic_order_cnt_lsb_minus4 + 4);
			total += get1(&i);	/* used_by_curr_pic_lt_flag */
			if (get1(&i))		/* delta_poc_msb_present_flag */
				get_ue(&i);
		}
	} else {
		from = i;
	}

	/* The rest stays as it is */
	if (pic->slice_parsing_fields.bits.sps_temporal_mvp_enabled_flag)
		mvp = get1(&i);
	if (pic->slice_parsing_fields.bits.sample_adaptive_offset_enabled_flag)
		sao = get(&i, 2);
	if (type != 2) {
		unsigned int lists = type ? 1 : 2;
		bool from_l0 = true;

		active[0] = pic->num_ref_idx_l0_default_active_minus1 + 1;
		active[1] = pic->num_ref_idx_l1_default_active_minus1 + 1;
		if (get1(&i))		/* num_ref_idx_active_override_flag */
			for (k = 0; k < lists; k++)
				active[k] = get_ue(&i) + 1;
		if (active[0] - 1 > 14 || active[1] - 1 > 14)
			REFUSE("a broken HEVC slice header");
		if (pic->slice_parsing_fields.bits.lists_modification_present_flag && total > 1)
			for (k = 0; k < lists; k++)
				if (get1(&i))
					for (n = 0; n < active[k]; n++)
						get(&i, bits_for(total));
		if (!type)
			get1(&i);	/* mvd_l1_zero_flag */
		if (pic->slice_parsing_fields.bits.cabac_init_present_flag)
			get1(&i);
		if (mvp) {
			if (!type)
				from_l0 = get1(&i);
			if (active[!from_l0] > 1)
				get_ue(&i);	/* collocated_ref_idx */
		}
		if (type ? pic->pic_fields.bits.weighted_pred_flag : pic->pic_fields.bits.weighted_bipred_flag)
			skip_hevc_weights(&i, active, lists);
		get_ue(&i);		/* five_minus_max_num_merge_cand */
	}
	get_se(&i);			/* slice_qp_delta */
	if (pic->slice_parsing_fields.bits.pps_slice_chroma_qp_offsets_present_flag) {
		get_se(&i);
		get_se(&i);
	}
	unfiltered = pic->slice_parsing_fields.bits.pps_disable_deblocking_filter_flag;
	if (pic->slice_parsing_fields.bits.deblocking_filter_override_enabled_flag && get1(&i)) {
		unfiltered = get1(&i);
		if (!unfiltered) {
			get_se(&i);
			get_se(&i);
		}
	}
	if (pic->pic_fields.bits.pps_loop_filter_across_slices_enabled_flag && (sao || !unfiltered))
		get1(&i);
	if (pic->pic_fields.bits.tiles_enabled_flag || pic->pic_fields.bits.entropy_coding_sync_enabled_flag) {
		n = get_ue(&i);		/* num_entry_point_offsets */
		if (n) {
			k = get_ue(&i) + 1;
			if (k > 32)
				REFUSE("a broken HEVC slice header");
			while (n-- && !i.end)
				get(&i, k);
		}
	}
	if (pic->slice_parsing_fields.bits.slice_segment_header_extension_present_flag)
		for (n = get_ue(&i); n && !i.end; n--)
			get(&i, 8);
	while (!i.end && (from.pos != i.pos || from.bit != i.bit))
		put(&o, get1(&from), 1);
	/* A one and zeros up to the full byte: if they are not here, something above was read wrong */
	k = get1(&i);
	while (i.bit)
		k &= !get1(&i);
	if (i.end || !k)
		REFUSE("an HEVC slice header that does not end where it should");
	put_align(&o);
	if (o.full || cap - o.len < len - i.pos)
		REFUSE("no room for the slice");
	memcpy(out + o.len, nal + i.pos, len - i.pos);
	return o.len + len - i.pos;
}
