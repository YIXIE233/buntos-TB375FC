// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 buntOS contributors
/*
 * AV1 headers, written from what VA-API carries of them.
 *
 * An application parses the stream itself and hands a VA-API driver the
 * numbers it found and the bare tiles. The decoder of the MT6897 parses the
 * stream too and wants whole temporal units, so the sequence header and the
 * frame headers are written again here. Section numbers are those of the AV1
 * specification.
 *
 * What does not come through VA-API, and what is written:
 *
 *   sequence header (5.5)
 *     enable_superres, enable_restoration, enable_warped_motion,
 *     enable_ref_frame_mvs, separate_uv_delta_q and the choice of the screen
 *     content tools only say what a frame header may contain: all are on
 *     level, timing, operating points, frame numbers, colours, reduced still
 *     picture header: do not change a pixel. The level is the one for 60
 *     frames a second, the rest is left out
 *     the largest frame: the size of the picture the sequence begins with
 *   frame header (5.9)
 *     show_existing_frame: the application shows the picture itself and does
 *     not tell the driver. So that there is something to show, every picture
 *     is written as a shown one. This changes nothing in how it is decoded.
 *     A hidden key frame becomes an intra-only frame: a shown key frame
 *     would throw away the references, and the two are decoded alike
 *     refresh_frame_flags: see below
 *     short signalling of the references, sizes taken from a reference:
 *     written out in full
 *     loop filter deltas, segmentation features, film grain: VA-API has the
 *     values after the update, so all of them are written, as an update
 *     global motion: written as the difference to the primary reference, so
 *     the parameters of each picture are kept
 *     ref_order_hint: the order hints of the pictures in the slots
 *     the size to show and what depends on the display: left out
 *   tile group (5.11): one, with sizes of four bytes
 *   refused
 *     10 and 12 bits, monochrome, large scale tiles, another picture size or
 *     sequence without a key frame
 *
 * refresh_frame_flags. The header of a picture says which of the eight
 * reference slots the picture goes to, and VA-API does not pass that on. It
 * shows only in the ref_frame_map of the next picture. But an application
 * asks for the frame of a picture before it sends the next one, so the driver
 * cannot always wait for that.
 *
 * The slots of the decoder need not be those of the stream, as long as every
 * reference points at the right picture. So the slots are managed here:
 *
 *   - Often some slots of the stream hold the same picture, and there is
 *     room for the new one in a slot that no longer matters (av1_room()). If
 *     the stream does not keep the picture, no harm is done.
 *   - With eight different pictures in the map the new one replaces one of
 *     them, or is not kept, and only the next map tells (av1_kept()). The
 *     driver holds such a picture back until the next one comes. If somebody
 *     asks for its frame before that, the picture is decoded without being
 *     kept, which leaves all slots alone. If the next map has it after all, it
 *     is decoded a second time, hidden, in front of the next picture.
 */
#include <string.h>

#include "mt6897_av1.h"

#define MAX_W		4096
#define MAX_H		2176
#define MAX_TILES	64	/* in a row or column */

#define OBU_SEQUENCE	1
#define OBU_DELIMITER	2
#define OBU_FRAME	6

#define PRIMARY_NONE	7
#define ALL_SLOTS	0xff

#define ONE		(1 << 16)	/* 1.0 in a global motion parameter */

enum { KEY, INTER, INTRA_ONLY, SWITCH };

/* Writing bits */

struct out {
	uint8_t *p;
	size_t cap, len;
	unsigned int cur, bits;
	bool full;
};

static void put_byte(struct out *o, unsigned int byte)
{
	if (o->len >= o->cap) {
		o->full = true;
		return;
	}
	o->p[o->len++] = byte;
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

static void put_zeros(struct out *o)
{
	while (o->bits)
		put(o, 0, 1);
}

/* su(n) (4.10.6), for a value that fits */
static void put_su(struct out *o, int v, unsigned int n)
{
	put(o, (uint32_t)v & ((1u << n) - 1), n);
}

static unsigned int floor_log2(uint32_t v)
{
	return 31 - __builtin_clz(v);
}

/* ns(n) (4.10.7): a value below @n */
static void put_ns(struct out *o, uint32_t v, uint32_t n)
{
	unsigned int w = floor_log2(n) + 1;
	uint32_t m = (1u << w) - n;

	if (v < m) {
		put(o, v, w - 1);
	} else {
		put(o, (v + m) >> 1, w - 1);
		put(o, (v + m) & 1, 1);
	}
}

static void put_leb128(struct out *o, size_t v)
{
	do {
		put_byte(o, (v & 0x7f) | (v > 0x7f ? 0x80 : 0));
		v >>= 7;
	} while (v);
}

/* The header of an OBU that says its size, without extension (5.3.2) */
static void put_obu(struct out *o, unsigned int type, size_t len)
{
	put_byte(o, type << 3 | 2);
	put_leb128(o, len);
}

/* The sequence */

static bool taken(const VADecPictureParameterBufferAV1 *va, const char **why)
{
	const char *no = NULL;

	if (va->profile || va->bit_depth_idx > 1)
		no = "AV1 that is not Main with 8 or 10 bits";
	else if (va->seq_info_fields.fields.mono_chrome)
		no = "AV1 without colour";
	else if (!va->seq_info_fields.fields.subsampling_x || !va->seq_info_fields.fields.subsampling_y)
		no = "AV1 that is not 4:2:0";
	else if (va->pic_info_fields.bits.large_scale_tile || va->anchor_frames_num)
		no = "AV1 with large scale tiles";
	else if (va->frame_width_minus1 >= MAX_W || va->frame_height_minus1 >= MAX_H)
		no = "an AV1 picture that is too large";
	else if (va->seq_info_fields.fields.enable_order_hint && va->order_hint_bits_minus_1 > 7)
		no = "AV1 order hints that are too long";
	if (no)
		*why = no;
	return !no;
}

/* A temporal delimiter and a sequence header */
size_t av1_sequence(const VADecPictureParameterBufferAV1 *va, uint8_t *out, size_t cap, const char **why)
{
	unsigned int w = va->frame_width_minus1, h = va->frame_height_minus1, n;
	uint8_t body[64];
	struct out b = { .p = body, .cap = sizeof(body) }, o = { .p = out, .cap = cap };

	if (!taken(va, why))
		return 0;
	put(&b, 0, 3);						/* seq_profile */
	put(&b, va->seq_info_fields.fields.still_picture, 1);
	put(&b, 0, 1);						/* reduced_still_picture_header */
	put(&b, 0, 1);						/* timing_info_present_flag */
	put(&b, 0, 1);						/* initial_display_delay_present_flag */
	put(&b, 0, 5);						/* operating_points_cnt_minus_1 */
	put(&b, 0, 12);						/* operating_point_idc: everything */
	/* 4.1 holds 1920x1080 and 5.1 holds 3840x2160 at 60 frames a second (A.3) */
	put(&b, (w + 1) * (h + 1) <= 2359296 ? 9 : 13, 5);	/* seq_level_idx */
	put(&b, 0, 1);						/* seq_tier */
	n = w ? floor_log2(w) : 0;
	put(&b, n, 4);						/* frame_width_bits_minus_1 */
	put(&b, h ? floor_log2(h) : 0, 4);
	put(&b, w, n + 1);
	put(&b, h, (h ? floor_log2(h) : 0) + 1);
	put(&b, 0, 1);						/* frame_id_numbers_present_flag */
	put(&b, va->seq_info_fields.fields.use_128x128_superblock, 1);
	put(&b, va->seq_info_fields.fields.enable_filter_intra, 1);
	put(&b, va->seq_info_fields.fields.enable_intra_edge_filter, 1);
	put(&b, va->seq_info_fields.fields.enable_interintra_compound, 1);
	put(&b, va->seq_info_fields.fields.enable_masked_compound, 1);
	put(&b, 1, 1);						/* enable_warped_motion */
	put(&b, va->seq_info_fields.fields.enable_dual_filter, 1);
	put(&b, va->seq_info_fields.fields.enable_order_hint, 1);
	if (va->seq_info_fields.fields.enable_order_hint) {
		put(&b, va->seq_info_fields.fields.enable_jnt_comp, 1);
		put(&b, 1, 1);					/* enable_ref_frame_mvs */
	}
	put(&b, 1, 1);						/* seq_choose_screen_content_tools */
	put(&b, 1, 1);						/* seq_choose_integer_mv */
	if (va->seq_info_fields.fields.enable_order_hint)
		put(&b, va->order_hint_bits_minus_1, 3);
	put(&b, 1, 1);						/* enable_superres */
	put(&b, va->seq_info_fields.fields.enable_cdef, 1);
	put(&b, 1, 1);						/* enable_restoration */
	put(&b, va->bit_depth_idx, 1);				/* high_bitdepth */
	put(&b, 0, 1);						/* mono_chrome */
	put(&b, 0, 1);						/* color_description_present_flag */
	put(&b, va->seq_info_fields.fields.color_range, 1);
	put(&b, 0, 2);						/* chroma_sample_position */
	put(&b, 1, 1);						/* separate_uv_delta_q */
	put(&b, va->seq_info_fields.fields.film_grain_params_present, 1);
	put(&b, 1, 1);						/* trailing_bits() */
	put_zeros(&b);

	put_obu(&o, OBU_DELIMITER, 0);
	put_obu(&o, OBU_SEQUENCE, b.len);
	for (n = 0; n < b.len; n++)
		put_byte(&o, body[n]);
	if (o.full) {
		*why = "no room for the sequence header";
		return 0;
	}
	return o.len;
}

/* The slots */

static unsigned int type_of(const struct av1_pic *p)
{
	return p->va.pic_info_fields.bits.frame_type;
}

bool av1_starts(const struct av1_pic *p)
{
	int i;

	if (type_of(p) != KEY)
		return false;
	if (p->va.pic_info_fields.bits.show_frame)
		return true;
	/* A hidden one leaves the pictures before it alone, if there are any */
	for (i = 0; i < AV1_SLOTS; i++)
		if (p->map[i])
			return false;
	return true;
}

static bool in_map(const struct av1_pic *p, uint64_t id)
{
	int i;

	for (i = 0; i < AV1_SLOTS; i++)
		if (p->map[i] == id)
			return true;
	return false;
}

/* A slot whose picture is not in the map of @p any more */
static unsigned int unused_slot(const struct av1_pic *p, const struct av1_slot *slots)
{
	int i;

	for (i = 0; i < AV1_SLOTS; i++)
		if (!slots[i].id || !in_map(p, slots[i].id))
			return 1u << i;
	/* A picture that is in two slots needs only one */
	for (i = 1; i < AV1_SLOTS; i++) {
		int k;

		for (k = 0; k < i; k++)
			if (slots[k].id == slots[i].id)
				return 1u << i;
	}
	return 0;
}

unsigned int av1_room(const struct av1_pic *p, const struct av1_slot *slots)
{
	if (av1_starts(p) || type_of(p) == SWITCH)
		return ALL_SLOTS;
	return unused_slot(p, slots);
}

unsigned int av1_kept(const struct av1_pic *p, const struct av1_pic *next, const struct av1_slot *slots)
{
	if (av1_starts(next) || !in_map(next, p->id))
		return 0;
	return unused_slot(next, slots);
}

/* Global motion (5.9.24), clean of what its type does not use */
static bool read_gm(const VAWarpedMotionParamsAV1 *wm, int32_t gm[6])
{
	int i;

	for (i = 0; i < 6; i++)
		gm[i] = i % 3 == 2 ? ONE : 0;
	if ((unsigned int)wm->wmtype > VAAV1TransformationAffine)
		return false;
	if (wm->wmtype == VAAV1TransformationIdentity)
		return true;
	gm[0] = wm->wmmat[0];
	gm[1] = wm->wmmat[1];
	if (wm->wmtype == VAAV1TransformationTranslation)
		return true;
	for (i = 2; i < 6; i++)
		gm[i] = wm->wmmat[i];
	return wm->wmtype == VAAV1TransformationAffine || (gm[4] == -(int64_t)gm[3] && gm[5] == gm[2]);
}

void av1_store(const struct av1_pic *p, struct av1_slot *slots, unsigned int refresh)
{
	static const VAWarpedMotionParamsAV1 none;
	bool intra = type_of(p) == KEY || type_of(p) == INTRA_ONLY;
	int i, k;

	for (i = 0; i < AV1_SLOTS; i++) {
		if (!(refresh >> i & 1))
			continue;
		slots[i].id = p->id;
		slots[i].order_hint = p->va.order_hint;
		for (k = 0; k < 7; k++)
			read_gm(intra ? &none : &p->va.wm[k], slots[i].gm[k]);
	}
}

/* The frame */

struct frame {
	const VADecPictureParameterBufferAV1 *va;
	const struct av1_slot *slots;
	uint8_t ref[7];			/* the slots of the references */
	bool intra, lossless;
	bool sct, integer_mv, intrabc, superres;	/* as in the header, with what follows from it */
	unsigned int width, height;	/* as coded, before the upscaling */
	unsigned int tiles;
	const char *why;
};

/* 5.9.3 */
static int distance(const struct frame *f, unsigned int a, unsigned int b)
{
	int m = 1 << f->va->order_hint_bits_minus_1, diff = (int)a - (int)b;

	if (!f->va->seq_info_fields.fields.enable_order_hint)
		return 0;
	return (diff & (m - 1)) - (diff & m);
}

static unsigned int tile_log2(unsigned int block, unsigned int target)
{
	unsigned int k = 0;

	while (block << k < target)
		k++;
	return k;
}

/* How often to split @n superblocks in two for @tiles tiles of the same size, or -1 */
static int uniform_log2(unsigned int n, unsigned int tiles, unsigned int min, unsigned int max)
{
	unsigned int k, size;

	for (k = min; k <= max; k++) {
		size = (n + (1u << k) - 1) >> k;
		if ((n + size - 1) / size == tiles)
			return k;
	}
	return -1;
}

/* The sizes of the tiles in one direction. Returns the largest, or 0 */
static unsigned int put_tile_sizes(struct out *o, const uint16_t *minus_1, unsigned int tiles, unsigned int left,
				   unsigned int max)
{
	unsigned int i, size, most, widest = 0;

	for (i = 0; i < tiles; i++) {
		most = left < max ? left : max;
		size = i + 1 < tiles ? minus_1[i] + 1u : left;
		if (!size || size > most)
			return 0;
		put_ns(o, size - 1, most);
		left -= size;
		if (size > widest)
			widest = size;
	}
	return widest;
}

/* 5.9.15 */
static bool put_tiles(struct out *o, struct frame *f)
{
	const VADecPictureParameterBufferAV1 *va = f->va;
	unsigned int shift = va->seq_info_fields.fields.use_128x128_superblock ? 7 : 6;
	/* In superblocks. The size in blocks of 8x8 comes first, but gives the same */
	unsigned int cols = (f->width + (1u << shift) - 1) >> shift, rows = (f->height + (1u << shift) - 1) >> shift;
	unsigned int max_width = 4096 >> shift, max_area = (4096 * 2304) >> (2 * shift);
	unsigned int min_cols = tile_log2(max_width, cols), min = tile_log2(max_area, rows * cols), log2;

	f->why = "AV1 tiles that do not fit the picture";
	if (!va->tile_cols || !va->tile_rows || va->tile_cols > MAX_TILES || va->tile_rows > MAX_TILES)
		return false;
	f->tiles = va->tile_cols * va->tile_rows;
	if (min_cols > min)
		min = min_cols;
	put(o, va->pic_info_fields.bits.uniform_tile_spacing_flag, 1);
	if (va->pic_info_fields.bits.uniform_tile_spacing_flag) {
		unsigned int max = tile_log2(1, cols < MAX_TILES ? cols : MAX_TILES);
		int c = uniform_log2(cols, va->tile_cols, min_cols, max), r;

		if (c < 0)
			return false;
		put(o, ~0u, c - min_cols);
		put(o, 0, (unsigned int)c < max);
		min = min > (unsigned int)c ? min - c : 0;
		max = tile_log2(1, rows < MAX_TILES ? rows : MAX_TILES);
		r = uniform_log2(rows, va->tile_rows, min, max);
		if (r < 0)
			return false;
		put(o, ~0u, r - min);
		put(o, 0, (unsigned int)r < max);
		log2 = c + r;
	} else {
		unsigned int widest = put_tile_sizes(o, va->width_in_sbs_minus_1, va->tile_cols, cols, max_width);
		unsigned int max_height;

		if (!widest)
			return false;
		max_height = (min ? (rows * cols) >> (min + 1) : rows * cols) / widest;
		if (!put_tile_sizes(o, va->height_in_sbs_minus_1, va->tile_rows, rows, max_height ? max_height : 1))
			return false;
		log2 = tile_log2(1, va->tile_cols) + tile_log2(1, va->tile_rows);
	}
	if (log2) {
		if (va->context_update_tile_id >= f->tiles)
			return false;
		put(o, va->context_update_tile_id, log2);
		put(o, AV1_TILE_SIZE - 1, 2);			/* tile_size_bytes_minus_1 */
	}
	return true;
}

static bool put_delta_q(struct out *o, int v)
{
	put(o, v != 0, 1);
	if (v)
		put_su(o, v, 7);
	return v >= -64 && v <= 63;
}

/* 5.9.12 */
static bool put_quantizer(struct out *o, struct frame *f)
{
	const VADecPictureParameterBufferAV1 *va = f->va;
	bool differ = va->u_dc_delta_q != va->v_dc_delta_q || va->u_ac_delta_q != va->v_ac_delta_q, ok;

	put(o, va->base_qindex, 8);
	ok = put_delta_q(o, va->y_dc_delta_q);
	put(o, differ, 1);
	ok &= put_delta_q(o, va->u_dc_delta_q);
	ok &= put_delta_q(o, va->u_ac_delta_q);
	if (differ) {
		ok &= put_delta_q(o, va->v_dc_delta_q);
		ok &= put_delta_q(o, va->v_ac_delta_q);
	}
	put(o, va->qmatrix_fields.bits.using_qmatrix, 1);
	if (va->qmatrix_fields.bits.using_qmatrix) {
		put(o, va->qmatrix_fields.bits.qm_y, 4);
		put(o, va->qmatrix_fields.bits.qm_u, 4);
		put(o, va->qmatrix_fields.bits.qm_v, 4);
	}
	f->why = "an AV1 quantizer out of range";
	return ok;
}

/* 5.9.14, and whether the picture is lossless (5.9.2) */
static bool put_segments(struct out *o, struct frame *f, unsigned int primary)
{
	static const uint8_t bits[8] = { 8, 6, 6, 6, 6, 3, 0, 0 };
	const VADecPictureParameterBufferAV1 *va = f->va;
	const VASegmentationStructAV1 *seg = &va->seg_info;
	bool on = seg->segment_info_fields.bits.enabled;
	int i, j;

	f->why = "an AV1 segment feature out of range";
	put(o, on, 1);
	if (on) {
		if (primary != PRIMARY_NONE) {
			put(o, seg->segment_info_fields.bits.update_map, 1);
			if (seg->segment_info_fields.bits.update_map)
				put(o, seg->segment_info_fields.bits.temporal_update, 1);
			put(o, 1, 1);				/* segmentation_update_data */
		}
		for (i = 0; i < 8; i++) {
			for (j = 0; j < 8; j++) {
				int v = seg->feature_data[i][j], max = (1 << bits[j]) - 1;

				put(o, seg->feature_mask[i] >> j, 1);
				if (!(seg->feature_mask[i] >> j & 1))
					continue;
				if (v > max || v < (j < 5 ? -max : 0))
					return false;
				put_su(o, v, bits[j] + (j < 5));
			}
		}
	}
	f->lossless = !va->y_dc_delta_q && !va->u_dc_delta_q && !va->u_ac_delta_q && !va->v_dc_delta_q &&
		      !va->v_ac_delta_q;
	for (i = 0; i < 8; i++)
		if (va->base_qindex + (on && seg->feature_mask[i] & 1 ? seg->feature_data[i][0] : 0) > 0)
			f->lossless = false;
	return true;
}

/* 5.9.11, 5.9.19, 5.9.20 */
static bool put_filters(struct out *o, struct frame *f)
{
	static const uint8_t lr_type[4] = { 0, 2, 3, 1 };	/* the inverse of Remap_Lr_Type */
	const VADecPictureParameterBufferAV1 *va = f->va;
	unsigned int types[3] = {
		va->loop_restoration_fields.bits.yframe_restoration_type,
		va->loop_restoration_fields.bits.cbframe_restoration_type,
		va->loop_restoration_fields.bits.crframe_restoration_type,
	};
	unsigned int shift = va->loop_restoration_fields.bits.lr_unit_shift;
	bool ok;
	int i;

	f->why = "an AV1 filter out of range";
	if (f->intrabc)
		return true;
	if (!f->lossless) {
		ok = va->filter_level[0] < 64 && va->filter_level[1] < 64;
		put(o, va->filter_level[0], 6);
		put(o, va->filter_level[1], 6);
		if (va->filter_level[0] || va->filter_level[1]) {
			ok &= va->filter_level_u < 64 && va->filter_level_v < 64;
			put(o, va->filter_level_u, 6);
			put(o, va->filter_level_v, 6);
		}
		put(o, va->loop_filter_info_fields.bits.sharpness_level, 3);
		put(o, va->loop_filter_info_fields.bits.mode_ref_delta_enabled, 1);
		if (va->loop_filter_info_fields.bits.mode_ref_delta_enabled) {
			put(o, 1, 1);				/* loop_filter_delta_update */
			for (i = 0; i < 10; i++) {
				int v = i < 8 ? va->ref_deltas[i] : va->mode_deltas[i - 8];

				ok &= v >= -64 && v <= 63;
				put(o, 1, 1);			/* update_ref_delta, update_mode_delta */
				put_su(o, v, 7);
			}
		}
		if (va->seq_info_fields.fields.enable_cdef) {
			ok &= va->cdef_damping_minus_3 < 4 && va->cdef_bits < 4;
			if (!ok)
				return false;
			put(o, va->cdef_damping_minus_3, 2);
			put(o, va->cdef_bits, 2);
			for (i = 0; i < 1 << va->cdef_bits; i++) {
				ok &= va->cdef_y_strengths[i] < 64 && va->cdef_uv_strengths[i] < 64;
				put(o, va->cdef_y_strengths[i], 6);
				put(o, va->cdef_uv_strengths[i], 6);
			}
		}
		if (!ok)
			return false;
	}
	if (f->lossless && !f->superres)
		return true;
	for (i = 0; i < 3; i++)
		put(o, lr_type[types[i]], 2);
	if (types[0] || types[1] || types[2]) {
		if (va->seq_info_fields.fields.use_128x128_superblock) {
			ok = shift == 1 || shift == 2;
			put(o, shift - 1, 1);
		} else {
			ok = shift <= 2;
			put(o, shift > 0, 1);
			if (shift)
				put(o, shift - 1, 1);
		}
		if (types[1] || types[2])
			put(o, va->loop_restoration_fields.bits.lr_uv_shift, 1);
		return ok;
	}
	return true;
}

/* 5.9.22: whether the references allow skip mode */
static bool skip_mode_allowed(const struct frame *f)
{
	int i, forward = -1, second = -1, hint, now = f->va->order_hint;
	bool backward = false;

	if (f->intra || !f->va->mode_control_fields.bits.reference_select ||
	    !f->va->seq_info_fields.fields.enable_order_hint)
		return false;
	for (i = 0; i < 7; i++) {
		hint = f->slots[f->ref[i]].order_hint;
		if (distance(f, hint, now) > 0)
			backward = true;
		else if (distance(f, hint, now) < 0 && (forward < 0 || distance(f, hint, forward) > 0))
			forward = hint;
	}
	if (forward < 0 || backward)
		return forward >= 0;
	for (i = 0; i < 7; i++) {
		hint = f->slots[f->ref[i]].order_hint;
		if (distance(f, hint, forward) < 0)
			second = hint;
	}
	return second >= 0;
}

/* A value of 0..@mx-1 near @r, the inverse of 5.9.27 and 5.9.28 */
static void put_subexp(struct out *o, int mx, int r, int v)
{
	int i = 0, mk = 0, b, a;

	if (r << 1 > mx) {
		r = mx - 1 - r;
		v = mx - 1 - v;
	}
	if (v <= 2 * r)
		v = v < r ? 2 * (r - v) - 1 : 2 * (v - r);
	for (;;) {
		b = i ? 3 + i - 1 : 3;
		a = 1 << b;
		if (mx <= mk + 3 * a) {
			put_ns(o, v - mk, mx - mk);
			return;
		}
		put(o, v >= mk + a, 1);
		if (v < mk + a) {
			put(o, v - mk, b);
			return;
		}
		i++;
		mk += a;
	}
}

/* 5.9.24, 5.9.25 */
static bool put_global_motion(struct out *o, struct frame *f, unsigned int primary)
{
	static const uint8_t order[6] = { 2, 3, 4, 5, 0, 1 };
	const VADecPictureParameterBufferAV1 *va = f->va;
	int ref, k;

	f->why = "AV1 global motion that cannot be written";
	for (ref = 0; ref < 7; ref++) {
		VAAV1TransformationType type = va->wm[ref].wmtype;
		int32_t gm[6];

		if (!read_gm(&va->wm[ref], gm))
			return false;
		put(o, type != VAAV1TransformationIdentity, 1);
		if (type == VAAV1TransformationIdentity)
			continue;
		put(o, type == VAAV1TransformationRotzoom, 1);
		if (type != VAAV1TransformationRotzoom)
			put(o, type == VAAV1TransformationTranslation, 1);
		for (k = type == VAAV1TransformationTranslation ? 4 : 0; k < 6; k++) {
			int i = order[k], abs_bits = 12, prec_bits = 15, diff, mx, r, v;
			int one = i % 3 == 2 ? ONE : 0;
			int prev = primary == PRIMARY_NONE ? one : f->slots[f->ref[primary]].gm[ref][i];

			if (type == VAAV1TransformationRotzoom && (i == 4 || i == 5))
				continue;
			if (i < 2) {
				prec_bits = 6;
				if (type == VAAV1TransformationTranslation) {
					abs_bits = 9 - !va->pic_info_fields.bits.allow_high_precision_mv;
					prec_bits = 3 - !va->pic_info_fields.bits.allow_high_precision_mv;
				}
			}
			diff = 16 - prec_bits;
			mx = 1 << abs_bits;
			r = (prev >> diff) - (one >> diff);
			v = (int)(((int64_t)gm[i] - one) >> diff);
			if ((int64_t)v * (1 << diff) + one != gm[i] || v < -mx || v > mx || r < -mx || r > mx)
				return false;
			put_subexp(o, 2 * mx + 1, r + mx, v + mx);
		}
	}
	return true;
}

/* 5.9.30 */
static bool put_grain(struct out *o, struct frame *f)
{
	const VAFilmGrainStructAV1 *g = &f->va->film_grain_info;
	bool from_luma = g->film_grain_info_fields.bits.chroma_scaling_from_luma;
	unsigned int lag = g->film_grain_info_fields.bits.ar_coeff_lag, n = 2 * lag * (lag + 1), i;
	unsigned int cb = g->num_cb_points, cr = g->num_cr_points;

	f->why = "AV1 film grain out of range";
	put(o, g->film_grain_info_fields.bits.apply_grain, 1);
	if (!g->film_grain_info_fields.bits.apply_grain)
		return true;
	if (g->num_y_points > 14 || cb > 10 || cr > 10 || g->cb_offset > 511 || g->cr_offset > 511)
		return false;
	put(o, g->grain_seed, 16);
	if (f->va->pic_info_fields.bits.frame_type == INTER)
		put(o, 1, 1);					/* update_grain */
	put(o, g->num_y_points, 4);
	for (i = 0; i < g->num_y_points; i++) {
		put(o, g->point_y_value[i], 8);
		put(o, g->point_y_scaling[i], 8);
	}
	put(o, from_luma, 1);
	if (from_luma || !g->num_y_points) {
		if (cb || cr)
			return false;
	} else {
		put(o, cb, 4);
		for (i = 0; i < cb; i++) {
			put(o, g->point_cb_value[i], 8);
			put(o, g->point_cb_scaling[i], 8);
		}
		put(o, cr, 4);
		for (i = 0; i < cr; i++) {
			put(o, g->point_cr_value[i], 8);
			put(o, g->point_cr_scaling[i], 8);
		}
	}
	put(o, g->film_grain_info_fields.bits.grain_scaling_minus_8, 2);
	put(o, lag, 2);
	if (g->num_y_points) {
		for (i = 0; i < n; i++)
			put(o, g->ar_coeffs_y[i] + 128, 8);
		n++;
	}
	for (i = 0; i < n && (from_luma || cb); i++)
		put(o, g->ar_coeffs_cb[i] + 128, 8);
	for (i = 0; i < n && (from_luma || cr); i++)
		put(o, g->ar_coeffs_cr[i] + 128, 8);
	put(o, g->film_grain_info_fields.bits.ar_coeff_shift_minus_6, 2);
	put(o, g->film_grain_info_fields.bits.grain_scale_shift, 2);
	if (cb) {
		put(o, g->cb_mult, 8);
		put(o, g->cb_luma_mult, 8);
		put(o, g->cb_offset, 9);
	}
	if (cr) {
		put(o, g->cr_mult, 8);
		put(o, g->cr_luma_mult, 8);
		put(o, g->cr_offset, 9);
	}
	put(o, g->film_grain_info_fields.bits.overlap_flag, 1);
	put(o, g->film_grain_info_fields.bits.clip_to_restricted_range, 1);
	return true;
}

/* 5.9.2 up to the tiles */
static bool put_head(struct out *o, struct frame *f, const struct av1_pic *p, unsigned int refresh, bool show)
{
	const VADecPictureParameterBufferAV1 *va = &p->va;
	bool hints = va->seq_info_fields.fields.enable_order_hint;
	unsigned int type = type_of(p), bits = hints ? va->order_hint_bits_minus_1 + 1 : 0;
	bool resilient = va->pic_info_fields.bits.error_resilient_mode;
	int i, k;

	if (type == KEY && refresh != ALL_SLOTS)
		type = INTRA_ONLY;
	f->intra = type == KEY || type == INTRA_ONLY;
	f->sct = va->pic_info_fields.bits.allow_screen_content_tools;
	f->integer_mv = f->intra || (f->sct && va->pic_info_fields.bits.force_integer_mv);
	f->superres = va->pic_info_fields.bits.use_superres;
	f->intrabc = f->intra && f->sct && !f->superres && va->pic_info_fields.bits.allow_intrabc;
	f->width = va->frame_width_minus1 + 1u;
	f->height = va->frame_height_minus1 + 1u;

	put(o, 0, 1);						/* show_existing_frame */
	put(o, type, 2);
	put(o, show, 1);
	if (!show)
		put(o, 1, 1);					/* showable_frame */
	if (type == SWITCH || (type == KEY && show))
		resilient = true;
	else
		put(o, resilient, 1);
	put(o, va->pic_info_fields.bits.disable_cdf_update, 1);
	put(o, f->sct, 1);
	if (f->sct)
		put(o, f->integer_mv, 1);
	if (type != SWITCH)
		put(o, 0, 1);					/* frame_size_override_flag */
	f->why = "an AV1 order hint out of range";
	if (bits < 8 && va->order_hint >> bits)
		return false;
	put(o, va->order_hint, bits);
	if (!f->intra && !resilient)
		put(o, va->primary_ref_frame, 3);
	if (type != SWITCH && !(type == KEY && show))
		put(o, refresh, 8);
	if ((!f->intra || refresh != ALL_SLOTS) && resilient && hints)
		for (i = 0; i < AV1_SLOTS; i++)
			put(o, f->slots[i].order_hint, bits);	/* ref_order_hint */

	if (!f->intra) {
		if (hints)
			put(o, 0, 1);				/* frame_refs_short_signaling */
		for (i = 0; i < 7; i++) {
			f->why = "an AV1 picture whose reference is missing";
			if (va->ref_frame_idx[i] >= AV1_SLOTS || !p->map[va->ref_frame_idx[i]])
				return false;
			for (k = 0; k < AV1_SLOTS && f->slots[k].id != p->map[va->ref_frame_idx[i]]; k++)
				;
			if (k == AV1_SLOTS)
				return false;
			f->ref[i] = k;
			put(o, k, 3);
		}
	}
	if (type == SWITCH) {	/* the size has to be there */
		put(o, f->width - 1, floor_log2(f->width > 1 ? f->width - 1 : 1) + 1);
		put(o, f->height - 1, floor_log2(f->height > 1 ? f->height - 1 : 1) + 1);
	}
	put(o, f->superres, 1);
	if (f->superres) {
		unsigned int denom = va->superres_scale_denominator;

		f->why = "an AV1 scale out of range";
		if (denom < 9 || denom > 16)
			return false;
		put(o, denom - 9, 3);
		f->width = (f->width * 8 + denom / 2) / denom;
	}
	put(o, 0, 1);						/* render_and_frame_size_different */
	if (f->intra) {
		if (f->sct && !f->superres)
			put(o, f->intrabc, 1);
	} else {
		if (!f->integer_mv)
			put(o, va->pic_info_fields.bits.allow_high_precision_mv, 1);
		f->why = "an AV1 filter out of range";
		if (va->interp_filter > 4)
			return false;
		put(o, va->interp_filter == 4, 1);
		if (va->interp_filter < 4)
			put(o, va->interp_filter, 2);
		put(o, va->pic_info_fields.bits.is_motion_mode_switchable, 1);
		if (!resilient && hints)
			put(o, va->pic_info_fields.bits.use_ref_frame_mvs, 1);
	}
	if (!va->pic_info_fields.bits.disable_cdf_update)
		put(o, va->pic_info_fields.bits.disable_frame_end_update_cdf, 1);
	return true;
}

/*
 * A picture as one frame OBU with all its tiles. @refresh is what av1_room()
 * or av1_kept() said, or 0. @slots is what the decoder has before the picture.
 */
size_t av1_frame(const struct av1_pic *p, const struct av1_slot *slots, unsigned int refresh, bool show,
		 uint8_t *out, size_t cap, const char **why)
{
	const VADecPictureParameterBufferAV1 *va = &p->va;
	struct frame f = { .va = va, .slots = slots };
	uint8_t head[AV1_HEAD_MAX];
	struct out b = { .p = head, .cap = sizeof(head) }, o = { .p = out, .cap = cap };
	unsigned int primary;
	bool resilient, skip;

	if (!taken(va, why))
		return 0;
	if (!put_head(&b, &f, p, refresh, show))
		goto refuse;
	resilient = va->pic_info_fields.bits.error_resilient_mode || type_of(p) == SWITCH;
	primary = f.intra || resilient ? PRIMARY_NONE : va->primary_ref_frame;
	f.why = "an AV1 primary reference out of range";
	if (primary > PRIMARY_NONE)
		goto refuse;
	if (!put_tiles(&b, &f) || !put_quantizer(&b, &f) || !put_segments(&b, &f, primary))
		goto refuse;

	/* 5.9.17, 5.9.18 */
	if (va->base_qindex)
		put(&b, va->mode_control_fields.bits.delta_q_present_flag, 1);
	if (va->base_qindex && va->mode_control_fields.bits.delta_q_present_flag) {
		put(&b, va->mode_control_fields.bits.log2_delta_q_res, 2);
		if (!f.intrabc) {
			put(&b, va->mode_control_fields.bits.delta_lf_present_flag, 1);
			if (va->mode_control_fields.bits.delta_lf_present_flag) {
				put(&b, va->mode_control_fields.bits.log2_delta_lf_res, 2);
				put(&b, va->mode_control_fields.bits.delta_lf_multi, 1);
			}
		}
	}
	if (!put_filters(&b, &f))
		goto refuse;
	if (!f.lossless)
		put(&b, va->mode_control_fields.bits.tx_mode == 2, 1);	/* tx_mode_select */
	if (!f.intra)
		put(&b, va->mode_control_fields.bits.reference_select, 1);
	skip = va->mode_control_fields.bits.skip_mode_present;
	f.why = "AV1 skip mode without references for it";
	if (skip_mode_allowed(&f))
		put(&b, skip, 1);
	else if (skip)
		goto refuse;
	if (!f.intra && !resilient)
		put(&b, va->pic_info_fields.bits.allow_warped_motion, 1);
	put(&b, va->mode_control_fields.bits.reduced_tx_set_used, 1);
	if (!f.intra && !put_global_motion(&b, &f, primary))
		goto refuse;
	if (va->seq_info_fields.fields.film_grain_params_present) {
		if (!show)
			put(&b, 0, 1);				/* the frame has been shown already */
		else if (!put_grain(&b, &f))
			goto refuse;
	}
	put_zeros(&b);
	if (f.tiles > 1) {
		put(&b, 0, 1);					/* tile_start_and_end_present_flag */
		put_zeros(&b);
	}

	f.why = "no room for the headers of an AV1 picture";
	if (b.full)
		goto refuse;
	put_obu(&o, OBU_FRAME, b.len + p->len);
	if (o.full || b.len > cap - o.len || p->len > cap - o.len - b.len)
		goto refuse;
	memcpy(out + o.len, head, b.len);
	memcpy(out + o.len + b.len, p->tiles, p->len);
	return o.len + b.len + p->len;
refuse:
	*why = f.why;
	return 0;
}
