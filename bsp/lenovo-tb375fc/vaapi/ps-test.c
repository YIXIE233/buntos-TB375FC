// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 buntOS contributors
/*
 * Tests of mt6897_ps.c that need no decoder: `make test`.
 *
 * The parameter sets are read back by a second reader that shares no code with
 * the writer, and compared with what went in. The rest is broken input, which
 * is there for the address sanitizer:
 *   make clean test CFLAGS='-g -fsanitize=address,undefined'
 */
#include <stdio.h>
#include <stdlib.h>

#include "mt6897_ps.c"

static int failures;

#define CHECK(c) do { \
	if (!(c)) { \
		failures++; \
		printf("%s:%d: %s\n", __func__, __LINE__, #c); \
	} \
} while (0)
#define SAME(got, want) do { \
	long g = (got), w = (want); \
	if (g != w) { \
		failures++; \
		printf("%s:%d: %s: %ld, not %ld\n", __func__, __LINE__, #want, g, w); \
	} \
} while (0)

/* The second reader: a NAL unit without the bytes against start codes, by bit number */

struct bits {
	uint8_t p[PS_MAX];
	size_t len, at;		/* in bits */
};

static unsigned int u(struct bits *b, int n)
{
	unsigned int v = 0;

	for (; n > 0; n--, b->at++)
		v = v * 2 + (b->at < b->len ? b->p[b->at / 8] / (1 << (7 - b->at % 8)) % 2 : 0);
	return v;
}

static long ue(struct bits *b)
{
	int zeros = 0;

	while (b->at < b->len && !u(b, 1))
		zeros++;
	return (1L << zeros) - 1 + u(b, zeros);
}

static long se(struct bits *b)
{
	long k = ue(b);

	return k % 2 ? (k + 1) / 2 : -(k / 2);
}

/* The NAL unit at @at; returns where the next one starts. No start code may be inside */
static size_t unwrap(const uint8_t *p, size_t len, size_t at, struct bits *b)
{
	size_t i, n = 0;

	memset(b, 0, sizeof(*b));
	CHECK(at + 4 < len && !memcmp(p + at, "\0\0\0\1", 4));
	for (i = at + 4; i < len; i++) {
		if (i + 3 < len && !memcmp(p + i, "\0\0\0\1", 4))
			break;
		if (i >= at + 6 && !p[i - 1] && !p[i - 2]) {
			CHECK(p[i] >= 3);
			if (p[i] == 3)
				continue;
		}
		b->p[n++] = p[i];
	}
	b->len = 8 * n;
	return i;
}

/* Nothing but the one and the zeros at the end may be left */
static void at_end(struct bits *b)
{
	SAME(u(b, 1), 1);
	CHECK(b->len - b->at < 8);
	SAME(u(b, 7), 0);
}

/* The same numbers in every run */
static uint32_t rnd(uint32_t n)
{
	static uint64_t s = 6897;

	s = s * 6364136223846793005ull + 1442695040888963407ull;
	return (uint32_t)(s >> 33) % n;
}

static void fill(void *p, size_t len)
{
	uint8_t *q = p;

	while (len--)
		*q++ = rnd(256);
}

static void test_bits(void)
{
	static const uint8_t header[] = { 0x67 };
	/* 00 00 00 | 00 00 01 | 00 00 02 | 00 00 03 | 00 00 04 */
	static const uint8_t in[] = { 0, 0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 0, 0, 4 };
	static const uint8_t want[] = { 0, 0, 0, 1, 0x67, 0, 0, 3, 0, 0, 3, 0, 1, 0, 0, 3, 2, 0, 0, 3, 3, 0, 0, 4 };
	uint8_t buf[256];
	struct out o = { .p = buf, .cap = sizeof(buf) };
	struct in i = { .p = buf, .pos = 5 };
	struct bits b;
	unsigned int k;
	int v;

	put_start(&o, header, 1);
	for (k = 0; k < sizeof(in); k++)
		put(&o, in[k], 8);
	SAME(o.len, sizeof(want));
	CHECK(!memcmp(buf, want, sizeof(want)));
	i.len = o.len;
	for (k = 0; k < sizeof(in); k++)
		SAME(get(&i, 8), in[k]);
	CHECK(!i.end);
	get1(&i);
	CHECK(i.end);

	/* Exp-Golomb codes as in the table of the standard: 1 010 011 00100, and signed 1 -1 2: 010 011 00100 */
	o = (struct out){ .p = buf, .cap = sizeof(buf) };
	for (k = 0; k < 4; k++)
		put_ue(&o, k);
	put_se(&o, 1);
	put_se(&o, -1);
	put_se(&o, 2);
	put_align(&o);
	CHECK(o.len == 3 && !memcmp(buf, "\xa6\x44\xc9", 3));

	for (v = -70000; v < 70000; v += 1 + rnd(900)) {
		o = (struct out){ .p = buf, .cap = sizeof(buf) };
		put_start(&o, header, 1);
		put_se(&o, v);
		put_ue(&o, v + 70000);
		put_align(&o);
		unwrap(buf, o.len, 0, &b);
		u(&b, 8);
		SAME(se(&b), v);
		SAME(ue(&b), v + 70000);
		at_end(&b);
		i = (struct in){ .p = buf, .len = o.len, .pos = 5 };
		SAME(get_se(&i), v);
		SAME(get_ue(&i), v + 70000);
	}

	/* A full buffer is said and not run over */
	o = (struct out){ .p = buf, .cap = 5 };
	put_start(&o, header, 1);
	CHECK(!o.full);
	put(&o, 0, 8);
	CHECK(o.full && o.len == 5);
}

static void random_h264(VAPictureParameterBufferH264 *pic, VAIQMatrixBufferH264 *iq)
{
	int i;

	memset(pic, 0, sizeof(*pic));
	fill(iq, sizeof(*iq));
	for (i = 0; i < (int)sizeof(*iq); i++)
		((uint8_t *)iq)[i] |= !((uint8_t *)iq)[i];
	if (!rnd(3))
		memset(iq, 16, sizeof(*iq));
	pic->picture_width_in_mbs_minus1 = rnd(256);
	pic->picture_height_in_mbs_minus1 = rnd(136);
	pic->num_ref_frames = rnd(17);
	pic->seq_fields.bits.chroma_format_idc = 1;
	pic->seq_fields.bits.frame_mbs_only_flag = 1;
	pic->seq_fields.bits.gaps_in_frame_num_value_allowed_flag = rnd(2);
	pic->seq_fields.bits.direct_8x8_inference_flag = rnd(2);
	pic->seq_fields.bits.log2_max_frame_num_minus4 = rnd(13);
	pic->seq_fields.bits.pic_order_cnt_type = 2 * rnd(2);
	pic->seq_fields.bits.log2_max_pic_order_cnt_lsb_minus4 = rnd(13);
	pic->pic_fields.value = 0;
	pic->pic_fields.bits.entropy_coding_mode_flag = rnd(2);
	pic->pic_fields.bits.weighted_pred_flag = rnd(2);
	pic->pic_fields.bits.weighted_bipred_idc = rnd(3);
	pic->pic_fields.bits.transform_8x8_mode_flag = rnd(2);
	pic->pic_fields.bits.constrained_intra_pred_flag = rnd(2);
	pic->pic_fields.bits.pic_order_present_flag = rnd(2);
	pic->pic_fields.bits.deblocking_filter_control_present_flag = rnd(2);
	pic->pic_fields.bits.redundant_pic_cnt_present_flag = rnd(2);
	pic->pic_init_qp_minus26 = (int)rnd(52) - 26;
	pic->pic_init_qs_minus26 = (int)rnd(52) - 26;
	pic->chroma_qp_index_offset = (int)rnd(25) - 12;
	pic->second_chroma_qp_index_offset = rnd(2) ? pic->chroma_qp_index_offset : (int)rnd(25) - 12;
}

/* The position of the k-th coefficient of a frame block of n x n, worked out by walking the diagonals */
static int zigzag(int n, int k)
{
	int x = 0, y = 0;

	while (k--) {
		if ((x + y) % 2 == 0) {
			if (x == n - 1)
				y++;
			else if (!y)
				x++;
			else
				x++, y--;
		} else {
			if (y == n - 1)
				x++;
			else if (!x)
				y++;
			else
				x--, y++;
		}
	}
	return y * n + x;
}

static void read_h264_list(struct bits *b, const uint8_t *want, int n)
{
	int last = 8, k;

	SAME(u(b, 1), 1);
	for (k = 0; k < n * n; k++) {
		last = (last + se(b) + 256) % 256;
		SAME(last, want[zigzag(n, k)]);
	}
}

static void test_h264_sets(void)
{
	static const VAProfile profiles[] = { VAProfileH264ConstrainedBaseline, VAProfileH264Main, VAProfileH264High };
	VAPictureParameterBufferH264 pic;
	VAIQMatrixBufferH264 iq;
	const char *why;
	struct bits b;
	int n, k;

	for (n = 0; n < 2000; n++) {
		uint8_t out[PS_MAX];
		unsigned int reorder = rnd(20), pps_id = rnd(256), l0 = rnd(32), l1 = rnd(32), idc, frames;
		VAProfile profile = profiles[rnd(3)];
		bool lists = false, t8;
		size_t len;

		random_h264(&pic, &iq);
		t8 = pic.pic_fields.bits.transform_8x8_mode_flag;
		for (k = 0; k < 96; k++)
			lists |= ((uint8_t *)iq.ScalingList4x4)[k] != 16;
		for (k = 0; t8 && k < 128; k++)
			lists |= ((uint8_t *)iq.ScalingList8x8)[k] != 16;

		why = NULL;
		len = ps_h264_sps(&pic, profile, &iq, reorder, out, sizeof(out), &why);
		CHECK(len && !why);
		SAME(unwrap(out, len, 0, &b), len);
		SAME(u(&b, 8), 0x67);
		idc = u(&b, 8);
		u(&b, 16);
		SAME(ue(&b), 0);
		if (profile == VAProfileH264High || lists || t8 ||
		    pic.chroma_qp_index_offset != pic.second_chroma_qp_index_offset)
			SAME(idc, 100);
		if (idc == 100) {
			SAME(ue(&b), 1);
			SAME(ue(&b), 0);
			SAME(ue(&b), 0);
			SAME(u(&b, 2), 0);
		}
		SAME(ue(&b), pic.seq_fields.bits.log2_max_frame_num_minus4);
		SAME(ue(&b), pic.seq_fields.bits.pic_order_cnt_type);
		if (!pic.seq_fields.bits.pic_order_cnt_type)
			SAME(ue(&b), pic.seq_fields.bits.log2_max_pic_order_cnt_lsb_minus4);
		SAME(ue(&b), pic.num_ref_frames);
		SAME(u(&b, 1), pic.seq_fields.bits.gaps_in_frame_num_value_allowed_flag);
		SAME(ue(&b), pic.picture_width_in_mbs_minus1);
		SAME(ue(&b), pic.picture_height_in_mbs_minus1);
		SAME(u(&b, 1), 1);
		SAME(u(&b, 1), pic.seq_fields.bits.direct_8x8_inference_flag);
		SAME(u(&b, 1), 0);
		SAME(u(&b, 1), 1);		/* VUI: only the bitstream restriction */
		SAME(u(&b, 8), 0);
		SAME(u(&b, 2), 3);
		SAME(ue(&b), 0);
		SAME(ue(&b), 0);
		SAME(ue(&b), 15);
		SAME(ue(&b), 15);
		frames = pic.num_ref_frames ? pic.num_ref_frames : 1;
		SAME(ue(&b), reorder < frames ? reorder : frames);
		SAME(ue(&b), frames);
		at_end(&b);

		len = ps_h264_pps(&pic, &iq, pps_id, l0, l1, out, sizeof(out), &why);
		CHECK(len && !why);
		SAME(unwrap(out, len, 0, &b), len);
		SAME(u(&b, 8), 0x68);
		SAME(ue(&b), pps_id);
		SAME(ue(&b), 0);
		SAME(u(&b, 1), pic.pic_fields.bits.entropy_coding_mode_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.pic_order_present_flag);
		SAME(ue(&b), 0);
		SAME(ue(&b), l0);
		SAME(ue(&b), l1);
		SAME(u(&b, 1), pic.pic_fields.bits.weighted_pred_flag);
		SAME(u(&b, 2), pic.pic_fields.bits.weighted_bipred_idc);
		SAME(se(&b), pic.pic_init_qp_minus26);
		SAME(se(&b), pic.pic_init_qs_minus26);
		SAME(se(&b), pic.chroma_qp_index_offset);
		SAME(u(&b, 1), pic.pic_fields.bits.deblocking_filter_control_present_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.constrained_intra_pred_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.redundant_pic_cnt_present_flag);
		if (lists || t8 || pic.chroma_qp_index_offset != pic.second_chroma_qp_index_offset) {
			SAME(u(&b, 1), t8);
			SAME(u(&b, 1), lists);
			for (k = 0; lists && k < 6; k++)
				read_h264_list(&b, iq.ScalingList4x4[k], 4);
			for (k = 0; lists && t8 && k < 2; k++)
				read_h264_list(&b, iq.ScalingList8x8[k], 8);
			SAME(se(&b), pic.second_chroma_qp_index_offset);
		}
		at_end(&b);
		for (k = 0; k < (int)len; k++)
			SAME(ps_h264_pps(&pic, &iq, pps_id, l0, l1, out, k, &why), 0);
	}

	/* What VA-API does not carry, or the decoder does not take */
#define REFUSED(change) do { \
	uint8_t out[PS_MAX]; \
	random_h264(&pic, &iq); \
	change; \
	why = NULL; \
	SAME(ps_h264_sps(&pic, VAProfileH264High, &iq, 0, out, sizeof(out), &why), 0); \
	CHECK(why); \
} while (0)
	REFUSED(pic.seq_fields.bits.pic_order_cnt_type = 1);
	REFUSED(pic.seq_fields.bits.frame_mbs_only_flag = 0);
	REFUSED(pic.pic_fields.bits.field_pic_flag = 1);
	REFUSED(pic.seq_fields.bits.chroma_format_idc = 2);
	REFUSED(pic.bit_depth_luma_minus8 = 2);
	REFUSED(pic.picture_width_in_mbs_minus1 = 256);
	REFUSED(pic.picture_height_in_mbs_minus1 = 65535);
	REFUSED(pic.num_ref_frames = 17);
#undef REFUSED
}

static void test_h264_slice(void)
{
	VAPictureParameterBufferH264 pic;
	VASliceParameterBufferH264 sp = { .num_ref_idx_l0_active_minus1 = 3, .num_ref_idx_l1_active_minus1 = 1 };
	VAIQMatrixBufferH264 iq;
	struct ps_h264_slice s;
	const char *why = NULL;
	int n;

	for (n = 0; n < 2000; n++) {
		uint8_t out[64], header = rnd(2) ? 0x65 : 0x41;
		struct out o = { .p = out, .cap = sizeof(out) };
		unsigned int type = header == 0x65 ? 2 : rnd(3), id = rnd(256), override = rnd(2);

		random_h264(&pic, &iq);
		put_start(&o, &header, 1);
		put_ue(&o, rnd(8160));
		put_ue(&o, type + 5 * rnd(2));
		put_ue(&o, id);
		put(&o, rnd(65536), pic.seq_fields.bits.log2_max_frame_num_minus4 + 4);
		if (header == 0x65)
			put_ue(&o, rnd(65536));
		if (!pic.seq_fields.bits.pic_order_cnt_type) {
			put(&o, rnd(65536), pic.seq_fields.bits.log2_max_pic_order_cnt_lsb_minus4 + 4);
			if (pic.pic_fields.bits.pic_order_present_flag)
				put_se(&o, (int)rnd(100) - 50);
		}
		if (pic.pic_fields.bits.redundant_pic_cnt_present_flag)
			put_ue(&o, 0);
		if (type == 1)
			put(&o, rnd(2), 1);
		if (type != 2)
			put(&o, override, 1);
		put(&o, 0xffff, 16);
		put_align(&o);
		CHECK(ps_h264_slice(&pic, &sp, out + 4, o.len - 4, &s, &why));
		SAME(s.idr, header == 0x65);
		SAME(s.intra, type == 2);
		SAME(s.pps_id, id);
		SAME(s.l0_default, type != 2 && !override ? 3 : -1);
		SAME(s.l1_default, type == 1 && !override ? 1 : -1);
	}
	CHECK(!ps_h264_slice(&pic, &sp, (const uint8_t *)"\x41", 1, &s, &why));
	CHECK(!ps_h264_slice(&pic, &sp, (const uint8_t *)"\x42\xff\xff\xff\xff", 5, &s, &why));	/* a data partition */
}

static void random_hevc(VAPictureParameterBufferHEVC *pic, VAIQMatrixBufferHEVC *iq)
{
	unsigned int ctb, min_cb, cols, rows, left, i;

	memset(pic, 0, sizeof(*pic));
	for (i = 0; i < 15; i++)
		pic->ReferenceFrames[i].flags = VA_PICTURE_HEVC_INVALID;
	fill(iq, sizeof(*iq));
	for (i = 0; i < sizeof(*iq); i++)
		((uint8_t *)iq)[i] |= !((uint8_t *)iq)[i];

	pic->pic_fields.value = rnd(1u << 30);
	pic->pic_fields.bits.chroma_format_idc = 1;
	pic->pic_fields.bits.separate_colour_plane_flag = 0;
	pic->slice_parsing_fields.value = rnd(1u << 30);
	ctb = 4 + rnd(3);
	min_cb = 3 + rnd(ctb - 2);
	pic->log2_min_luma_coding_block_size_minus3 = min_cb - 3;
	pic->log2_diff_max_min_luma_coding_block_size = ctb - min_cb;
	pic->log2_min_transform_block_size_minus2 = rnd(min_cb - 2 > 3 ? 3 : min_cb - 2);
	pic->log2_diff_max_min_transform_block_size =
		rnd((ctb > 5 ? 5 : ctb) - 2 - pic->log2_min_transform_block_size_minus2 + 1);
	pic->max_transform_hierarchy_depth_inter = rnd(ctb - 2 - pic->log2_min_transform_block_size_minus2 + 1);
	pic->max_transform_hierarchy_depth_intra = rnd(ctb - 2 - pic->log2_min_transform_block_size_minus2 + 1);
	pic->pic_width_in_luma_samples = (1 + rnd(4096 >> min_cb)) << min_cb;
	pic->pic_height_in_luma_samples = (1 + rnd(2176 >> min_cb)) << min_cb;
	pic->bit_depth_luma_minus8 = pic->bit_depth_chroma_minus8 = 2 * rnd(2);
	pic->pcm_sample_bit_depth_luma_minus1 = rnd(8 + pic->bit_depth_luma_minus8);
	pic->pcm_sample_bit_depth_chroma_minus1 = rnd(8 + pic->bit_depth_chroma_minus8);
	pic->log2_min_pcm_luma_coding_block_size_minus3 = rnd(3);
	pic->log2_diff_max_min_pcm_luma_coding_block_size =
		rnd(3 - pic->log2_min_pcm_luma_coding_block_size_minus3);
	pic->sps_max_dec_pic_buffering_minus1 = rnd(16);
	pic->log2_max_pic_order_cnt_lsb_minus4 = rnd(13);
	pic->num_ref_idx_l0_default_active_minus1 = rnd(15);
	pic->num_ref_idx_l1_default_active_minus1 = rnd(15);
	pic->num_extra_slice_header_bits = rnd(3);
	pic->init_qp_minus26 = (int)rnd(52) - 26;
	pic->pps_cb_qp_offset = (int)rnd(25) - 12;
	pic->pps_cr_qp_offset = (int)rnd(25) - 12;
	pic->pps_beta_offset_div2 = (int)rnd(13) - 6;
	pic->pps_tc_offset_div2 = (int)rnd(13) - 6;
	pic->diff_cu_qp_delta_depth = rnd(ctb - min_cb + 1);
	pic->log2_parallel_merge_level_minus2 = rnd(ctb - 1);

	cols = (pic->pic_width_in_luma_samples + (1 << ctb) - 1) >> ctb;
	rows = (pic->pic_height_in_luma_samples + (1 << ctb) - 1) >> ctb;
	pic->num_tile_columns_minus1 = rnd(cols < 20 ? cols : 20);
	pic->num_tile_rows_minus1 = rnd(rows < 22 ? rows : 22);
	left = cols - pic->num_tile_columns_minus1;
	for (i = 0; i < 19; i++) {
		pic->column_width_minus1[i] = i < pic->num_tile_columns_minus1 ? rnd(left < 256 ? left : 256) : 0;
		left -= pic->column_width_minus1[i];
	}
	left = rows - pic->num_tile_rows_minus1;
	for (i = 0; i < 21; i++) {
		pic->row_height_minus1[i] = i < pic->num_tile_rows_minus1 ? rnd(left < 256 ? left : 256) : 0;
		left -= pic->row_height_minus1[i];
	}
}

static void read_hevc_profile(struct bits *b, bool ten)
{
	SAME(u(b, 8), ten ? 2 : 1);
	SAME(u(b, 32) >> 29, ten ? 1 : 3);
	SAME(u(b, 4), 9);
	u(b, 32);
	SAME(u(b, 12), 0);
	CHECK(u(b, 8) >= 90);
	SAME(u(b, 16), 0);
}

static void read_hevc_order(struct bits *b, unsigned int max, unsigned int reorder)
{
	int i;

	SAME(u(b, 1), 1);
	for (i = 0; i < 7; i++) {
		SAME(ue(b), max);
		SAME(ue(b), reorder < max ? reorder : max);
		SAME(ue(b), 0);
	}
}

static void read_hevc_list(struct bits *b, const uint8_t *want, int side, int dc)
{
	int last = 8, x = 0, y = 0, k;

	SAME(u(b, 1), 1);
	if (dc >= 0) {
		last = se(b) + 8;
		SAME(last, dc);
	}
	for (k = 0; k < side * side; k++) {
		last = (last + se(b) + 256) % 256;
		SAME(last, want[y * side + x]);
		/* Up and to the right; then the next diagonal from its lower left */
		do {
			if (y == 0) {
				y = x + 1;
				x = 0;
			} else {
				y--;
				x++;
			}
		} while (k + 1 < side * side && (x >= side || y >= side));
	}
}

static void test_hevc_sets(void)
{
	VAPictureParameterBufferHEVC pic;
	VAIQMatrixBufferHEVC iq;
	const char *why;
	struct bits b;
	int n, k;

	for (n = 0; n < 2000; n++) {
		uint8_t out[PS_MAX];
		unsigned int reorder = rnd(20), pps_id = rnd(64);
		size_t len, at;
		bool ctl;

		random_hevc(&pic, &iq);
		why = NULL;
		len = ps_hevc_vps_sps(&pic, reorder, out, sizeof(out), &why);
		CHECK(len && !why);
		at = unwrap(out, len, 0, &b);
		SAME(u(&b, 16), 0x4001);
		SAME(u(&b, 4), 0);
		SAME(u(&b, 2), 3);
		SAME(u(&b, 6), 0);
		SAME(u(&b, 3), 6);
		SAME(u(&b, 1), 0);
		SAME(u(&b, 16), 0xffff);
		read_hevc_profile(&b, pic.bit_depth_luma_minus8);
		read_hevc_order(&b, pic.sps_max_dec_pic_buffering_minus1, reorder);
		SAME(u(&b, 6), 0);
		SAME(ue(&b), 0);
		SAME(u(&b, 2), 0);
		at_end(&b);

		SAME(unwrap(out, len, at, &b), len);
		SAME(u(&b, 16), 0x4201);
		SAME(u(&b, 4), 0);
		SAME(u(&b, 3), 6);
		SAME(u(&b, 1), 0);
		read_hevc_profile(&b, pic.bit_depth_luma_minus8);
		SAME(ue(&b), 0);
		SAME(ue(&b), 1);
		SAME(ue(&b), pic.pic_width_in_luma_samples);
		SAME(ue(&b), pic.pic_height_in_luma_samples);
		SAME(u(&b, 1), 0);
		SAME(ue(&b), pic.bit_depth_luma_minus8);
		SAME(ue(&b), pic.bit_depth_chroma_minus8);
		SAME(ue(&b), pic.log2_max_pic_order_cnt_lsb_minus4);
		read_hevc_order(&b, pic.sps_max_dec_pic_buffering_minus1, reorder);
		SAME(ue(&b), pic.log2_min_luma_coding_block_size_minus3);
		SAME(ue(&b), pic.log2_diff_max_min_luma_coding_block_size);
		SAME(ue(&b), pic.log2_min_transform_block_size_minus2);
		SAME(ue(&b), pic.log2_diff_max_min_transform_block_size);
		SAME(ue(&b), pic.max_transform_hierarchy_depth_inter);
		SAME(ue(&b), pic.max_transform_hierarchy_depth_intra);
		SAME(u(&b, 1), pic.pic_fields.bits.scaling_list_enabled_flag);
		if (pic.pic_fields.bits.scaling_list_enabled_flag)
			SAME(u(&b, 1), 0);
		SAME(u(&b, 1), pic.pic_fields.bits.amp_enabled_flag);
		SAME(u(&b, 1), pic.slice_parsing_fields.bits.sample_adaptive_offset_enabled_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.pcm_enabled_flag);
		if (pic.pic_fields.bits.pcm_enabled_flag) {
			SAME(u(&b, 4), pic.pcm_sample_bit_depth_luma_minus1);
			SAME(u(&b, 4), pic.pcm_sample_bit_depth_chroma_minus1);
			SAME(ue(&b), pic.log2_min_pcm_luma_coding_block_size_minus3);
			SAME(ue(&b), pic.log2_diff_max_min_pcm_luma_coding_block_size);
			SAME(u(&b, 1), pic.pic_fields.bits.pcm_loop_filter_disabled_flag);
		}
		SAME(ue(&b), 0);
		SAME(u(&b, 1), pic.slice_parsing_fields.bits.long_term_ref_pics_present_flag);
		if (pic.slice_parsing_fields.bits.long_term_ref_pics_present_flag)
			SAME(ue(&b), 0);
		SAME(u(&b, 1), pic.slice_parsing_fields.bits.sps_temporal_mvp_enabled_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.strong_intra_smoothing_enabled_flag);
		SAME(u(&b, 2), 0);
		at_end(&b);

		len = ps_hevc_pps(&pic, &iq, pps_id, out, sizeof(out), &why);
		CHECK(len && !why);
		SAME(unwrap(out, len, 0, &b), len);
		SAME(u(&b, 16), 0x4401);
		SAME(ue(&b), pps_id);
		SAME(ue(&b), 0);
		SAME(u(&b, 1), pic.slice_parsing_fields.bits.dependent_slice_segments_enabled_flag);
		SAME(u(&b, 1), pic.slice_parsing_fields.bits.output_flag_present_flag);
		SAME(u(&b, 3), pic.num_extra_slice_header_bits);
		SAME(u(&b, 1), pic.pic_fields.bits.sign_data_hiding_enabled_flag);
		SAME(u(&b, 1), pic.slice_parsing_fields.bits.cabac_init_present_flag);
		SAME(ue(&b), pic.num_ref_idx_l0_default_active_minus1);
		SAME(ue(&b), pic.num_ref_idx_l1_default_active_minus1);
		SAME(se(&b), pic.init_qp_minus26);
		SAME(u(&b, 1), pic.pic_fields.bits.constrained_intra_pred_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.transform_skip_enabled_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.cu_qp_delta_enabled_flag);
		if (pic.pic_fields.bits.cu_qp_delta_enabled_flag)
			SAME(ue(&b), pic.diff_cu_qp_delta_depth);
		SAME(se(&b), pic.pps_cb_qp_offset);
		SAME(se(&b), pic.pps_cr_qp_offset);
		SAME(u(&b, 1), pic.slice_parsing_fields.bits.pps_slice_chroma_qp_offsets_present_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.weighted_pred_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.weighted_bipred_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.transquant_bypass_enabled_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.tiles_enabled_flag);
		SAME(u(&b, 1), pic.pic_fields.bits.entropy_coding_sync_enabled_flag);
		if (pic.pic_fields.bits.tiles_enabled_flag) {
			SAME(ue(&b), pic.num_tile_columns_minus1);
			SAME(ue(&b), pic.num_tile_rows_minus1);
			SAME(u(&b, 1), 0);
			for (k = 0; k < pic.num_tile_columns_minus1; k++)
				SAME(ue(&b), pic.column_width_minus1[k]);
			for (k = 0; k < pic.num_tile_rows_minus1; k++)
				SAME(ue(&b), pic.row_height_minus1[k]);
			SAME(u(&b, 1), pic.pic_fields.bits.loop_filter_across_tiles_enabled_flag);
		}
		SAME(u(&b, 1), pic.pic_fields.bits.pps_loop_filter_across_slices_enabled_flag);
		ctl = u(&b, 1);
		if (ctl) {
			SAME(u(&b, 1), pic.slice_parsing_fields.bits.deblocking_filter_override_enabled_flag);
			SAME(u(&b, 1), pic.slice_parsing_fields.bits.pps_disable_deblocking_filter_flag);
			if (!pic.slice_parsing_fields.bits.pps_disable_deblocking_filter_flag) {
				SAME(se(&b), pic.pps_beta_offset_div2);
				SAME(se(&b), pic.pps_tc_offset_div2);
			}
		} else {
			CHECK(!pic.slice_parsing_fields.bits.deblocking_filter_override_enabled_flag &&
			      !pic.slice_parsing_fields.bits.pps_disable_deblocking_filter_flag &&
			      !pic.pps_beta_offset_div2 && !pic.pps_tc_offset_div2);
		}
		SAME(u(&b, 1), pic.pic_fields.bits.scaling_list_enabled_flag);
		if (pic.pic_fields.bits.scaling_list_enabled_flag) {
			for (k = 0; k < 6; k++)
				read_hevc_list(&b, iq.ScalingList4x4[k], 4, -1);
			for (k = 0; k < 6; k++)
				read_hevc_list(&b, iq.ScalingList8x8[k], 8, -1);
			for (k = 0; k < 6; k++)
				read_hevc_list(&b, iq.ScalingList16x16[k], 8, iq.ScalingListDC16x16[k]);
			for (k = 0; k < 2; k++)
				read_hevc_list(&b, iq.ScalingList32x32[k], 8, iq.ScalingListDC32x32[k]);
			SAME(ps_hevc_pps(&pic, NULL, pps_id, out, sizeof(out), &why), 0);
		}
		SAME(u(&b, 1), pic.slice_parsing_fields.bits.lists_modification_present_flag);
		SAME(ue(&b), pic.log2_parallel_merge_level_minus2);
		SAME(u(&b, 1), pic.slice_parsing_fields.bits.slice_segment_header_extension_present_flag);
		SAME(u(&b, 1), 0);
		at_end(&b);
	}

	/* Only 8 or 10 bits, the same for luma and chroma */
	for (unsigned int l = 0; l < 8; l++) {
		for (unsigned int c = 0; c < 8; c++) {
			uint8_t out[PS_MAX];

			random_hevc(&pic, &iq);
			pic.pic_fields.bits.pcm_enabled_flag = 0;
			pic.bit_depth_luma_minus8 = l;
			pic.bit_depth_chroma_minus8 = c;
			SAME(!!ps_hevc_vps_sps(&pic, 0, out, sizeof(out), &why), l == c && (!l || l == 2));
		}
	}
}

/*
 * A P slice whose header names a set of the SPS by its number. It has to come
 * out with the set itself, and with the same bits before and after it.
 */
static void test_hevc_slice(void)
{
	static const uint8_t header[] = { 1 << 1, 1 };	/* TRAIL_R */
	static const struct { int delta; unsigned int flag; } refs[] = {
		{ -4, VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE }, { 3, VA_PICTURE_HEVC_RPS_ST_CURR_AFTER }, { -1, 0 },
	};
	VAPictureParameterBufferHEVC pic;
	VAIQMatrixBufferHEVC iq;
	struct ps_hevc_slice s;
	const char *why = NULL;
	int n, k;

	for (n = 0; n < 2000; n++) {
		uint8_t in[256], out[1024], data[32];
		struct out o = { .p = in, .cap = sizeof(in) };
		unsigned int sets = 1 + rnd(64), qp = rnd(100), poc, poc_bits;
		struct bits b;
		size_t len;

		random_hevc(&pic, &iq);
		pic.pic_fields.value = 0;
		pic.pic_fields.bits.chroma_format_idc = 1;
		pic.pic_fields.bits.entropy_coding_sync_enabled_flag = 1;
		pic.slice_parsing_fields.value = 0;
		pic.num_extra_slice_header_bits = 0;
		pic.num_short_term_ref_pic_sets = sets;
		pic.CurrPic.pic_order_cnt = 100;
		for (k = 0; k < 3; k++) {
			pic.ReferenceFrames[k].flags = refs[k].flag;
			pic.ReferenceFrames[k].pic_order_cnt = 100 + refs[k].delta;
		}
		poc_bits = pic.log2_max_pic_order_cnt_lsb_minus4 + 4;
		poc = rnd(1u << poc_bits);
		fill(data, sizeof(data));
		if (rnd(2))
			memset(data, 0, 8);

		put_start(&o, header, 2);
		put(&o, 1, 1);			/* first_slice_segment_in_pic_flag */
		put_ue(&o, 5);			/* the picture parameter set */
		put_ue(&o, 1);			/* P */
		put(&o, poc, poc_bits);
		put(&o, 1, 1);			/* a set of the SPS */
		put(&o, rnd(sets), bits_for(sets));
		put(&o, 0, 1);			/* no other length of the list */
		put_ue(&o, 2);			/* five_minus_max_num_merge_cand */
		put_se(&o, (int)qp - 50);
		put_ue(&o, 2);			/* entry points */
		put_ue(&o, 15);
		put(&o, 0, 16);
		put(&o, 1, 16);
		put_align(&o);
		for (k = 0; k < (int)sizeof(data); k++)
			put(&o, data[k], 8);

		len = ps_hevc_slice(&pic, in + 4, o.len - 4, &s, out, sizeof(out), &why);
		CHECK(len);
		CHECK(!s.idr && !s.irap && s.output && s.pps_id == 5);
		unwrap(out, len, 0, &b);
		SAME(u(&b, 16), 0x0201);
		SAME(u(&b, 1), 1);
		SAME(ue(&b), 5);
		SAME(ue(&b), 1);
		SAME(u(&b, poc_bits), poc);
		SAME(u(&b, 1), 0);
		SAME(ue(&b), 2);		/* two before the picture, one after */
		SAME(ue(&b), 1);
		SAME(ue(&b), 0);		/* -1, which it only keeps */
		SAME(u(&b, 1), 0);
		SAME(ue(&b), 2);		/* -4 */
		SAME(u(&b, 1), 1);
		SAME(ue(&b), 2);		/* 3 */
		SAME(u(&b, 1), 1);
		SAME(u(&b, 1), 0);
		SAME(ue(&b), 2);
		SAME(se(&b), (int)qp - 50);
		SAME(ue(&b), 2);
		SAME(ue(&b), 15);
		SAME(u(&b, 32), 1);
		SAME(u(&b, 1), 1);
		while (b.at % 8)
			SAME(u(&b, 1), 0);
		for (k = 0; k < (int)sizeof(data); k++)
			SAME(u(&b, 8), data[k]);
		SAME(b.at, b.len);
		for (k = 0; k < (int)len; k++)
			SAME(ps_hevc_slice(&pic, in + 4, o.len - 4, &s, out, k, &why), 0);

		/* Without sets in the SPS it stays byte for byte */
		pic.num_short_term_ref_pic_sets = 0;
		len = ps_hevc_slice(&pic, in + 4, o.len - 4, &s, out, sizeof(out), &why);
		CHECK(len == o.len && !memcmp(in, out, len));
	}
}

/* Anything may come from an application: no byte outside the buffers is touched */
static void test_noise(void)
{
	int n;

	for (n = 0; n < 50000; n++) {
		size_t len = rnd(80), cap = rnd(700);
		uint8_t *nal = malloc(len + !len), *out = malloc(cap + !cap);
		VAPictureParameterBufferHEVC hevc;
		VAPictureParameterBufferH264 h264;
		VASliceParameterBufferH264 sp;
		VAIQMatrixBufferHEVC iq_hevc;
		VAIQMatrixBufferH264 iq_h264;
		struct ps_h264_slice hs;
		struct ps_hevc_slice s;
		const char *why = NULL;
		int k;

		if (!nal || !out)
			exit(1);
		fill(nal, len);
		fill(&sp, sizeof(sp));
		random_h264(&h264, &iq_h264);
		random_hevc(&hevc, &iq_hevc);
		hevc.num_short_term_ref_pic_sets = rnd(66);
		hevc.st_rps_bits = rnd(2) ? rnd(200) : 0;
		for (k = 0; k < 15; k++) {
			hevc.ReferenceFrames[k].flags = 1u << rnd(7);
			hevc.ReferenceFrames[k].pic_order_cnt = rnd(200);
		}
		if (n & 1) {
			/* A few wrong bytes in what was right */
			for (k = 0; k < 4; k++) {
				((uint8_t *)&hevc)[rnd(sizeof(hevc))] = rnd(256);
				((uint8_t *)&h264)[rnd(sizeof(h264))] = rnd(256);
				((uint8_t *)&iq_hevc)[rnd(sizeof(iq_hevc))] = 0;
			}
		}
		if (len > 1 && n & 2) {
			nal[0] = rnd(22) << 1;
			nal[1] = 1;
		}
		CHECK(ps_hevc_slice(&hevc, nal, len, &s, out, cap, &why) <= cap);
		CHECK(ps_hevc_vps_sps(&hevc, rnd(20), out, cap, &why) <= cap);
		CHECK(ps_hevc_pps(&hevc, &iq_hevc, rnd(70), out, cap, &why) <= cap);
		if (len && n & 2)
			nal[0] = rnd(2) ? 0x65 : 0x41;
		ps_h264_slice(&h264, &sp, nal, len, &hs, &why);
		CHECK(ps_h264_sps(&h264, VAProfileH264Main, &iq_h264, rnd(20), out, cap, &why) <= cap);
		CHECK(ps_h264_pps(&h264, &iq_h264, rnd(300), rnd(40), rnd(40), out, cap, &why) <= cap);
		free(nal);
		free(out);
	}
}

int main(void)
{
	test_bits();
	test_h264_sets();
	test_h264_slice();
	test_hevc_sets();
	test_hevc_slice();
	test_noise();
	if (failures) {
		printf("%d checks failed\n", failures);
		return 1;
	}
	puts("ok");
	return 0;
}
