// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 buntOS contributors
/*
 * Tests of mt6897_av1.c that need no decoder: `make test`.
 *
 * The headers of random pictures are read back by a second reader that shares
 * no code with the writer, and compared with what went in. Random streams
 * check that each reference is still in a slot, whatever the stream keeps and
 * whenever the application waits. The rest is broken input, which is there for
 * the address sanitizer:
 *   make clean test CFLAGS='-g -fsanitize=address,undefined'
 */
#include <stdio.h>
#include <stdlib.h>

#include "mt6897_av1.c"

static int failures;

#define CHECK(c) do { \
	if (!(c)) { \
		failures++; \
		printf("%s:%d: %s\n", __func__, __LINE__, #c); \
	} \
} while (0)
#define SAME(got, want) do { \
	long got_ = (got), want_ = (want); \
	if (got_ != want_) { \
		failures++; \
		printf("%s:%d: %s: %ld, not %ld\n", __func__, __LINE__, #want, got_, want_); \
	} \
} while (0)

/* The second reader */

struct bits {
	const uint8_t *p;
	size_t len, at;		/* in bits */
};

static unsigned int f(struct bits *b, int n)
{
	unsigned int v = 0;

	for (; n > 0; n--, b->at++)
		v = v * 2 + (b->at < b->len ? b->p[b->at / 8] / (1 << (7 - b->at % 8)) % 2 : 0);
	return v;
}

static int su(struct bits *b, int n)
{
	int v = f(b, n);

	return v >= 1 << (n - 1) ? v - (1 << n) : v;
}

static int ns(struct bits *b, int n)
{
	int w = 0, x = n, m, v;

	for (; x; x >>= 1)
		w++;
	m = (1 << w) - n;
	v = f(b, w - 1);
	return v < m ? v : v * 2 - m + (int)f(b, 1);
}

/* The next OBU: its type, and @b set to what is in it */
static int obu(const uint8_t **p, const uint8_t *end, struct bits *b)
{
	size_t size = 0;
	int type, shift = 0;

	if (end - *p < 2)
		return -1;
	SAME(**p & 0x87, 2);	/* no extension, with a size */
	type = *(*p)++ >> 3;
	do {
		size |= (size_t)(**p & 0x7f) << shift;
		shift += 7;
	} while (*(*p)++ & 0x80 && *p < end);
	CHECK(size <= (size_t)(end - *p));
	*b = (struct bits){ *p, size * 8, 0 };
	*p += size;
	return type;
}

static int rnd(int n)
{
	return rand() % n;
}

static void fill(void *p, size_t len)
{
	uint8_t *b = p;

	while (len--)
		*b++ = rand() >> 7;
}

#define SEQ(x) va->seq_info_fields.fields.x
#define PIC(x) va->pic_info_fields.bits.x
#define MODE(x) va->mode_control_fields.bits.x

static void read_sequence(const VADecPictureParameterBufferAV1 *va, const uint8_t *p, size_t len)
{
	const uint8_t *end = p + len;
	struct bits b;
	int wbits, hbits;

	SAME(obu(&p, end, &b), 2);
	SAME(b.len, 0);
	SAME(obu(&p, end, &b), 1);
	CHECK(p == end);
	SAME(f(&b, 3), 0);
	SAME(f(&b, 1), SEQ(still_picture));
	SAME(f(&b, 1 + 1 + 1), 0);
	SAME(f(&b, 5 + 12), 0);
	CHECK(f(&b, 5) > 7);
	SAME(f(&b, 1), 0);
	wbits = f(&b, 4) + 1;
	hbits = f(&b, 4) + 1;
	SAME(f(&b, wbits), va->frame_width_minus1);
	SAME(f(&b, hbits), va->frame_height_minus1);
	SAME(f(&b, 1), 0);
	SAME(f(&b, 1), SEQ(use_128x128_superblock));
	SAME(f(&b, 1), SEQ(enable_filter_intra));
	SAME(f(&b, 1), SEQ(enable_intra_edge_filter));
	SAME(f(&b, 1), SEQ(enable_interintra_compound));
	SAME(f(&b, 1), SEQ(enable_masked_compound));
	SAME(f(&b, 1), 1);
	SAME(f(&b, 1), SEQ(enable_dual_filter));
	SAME(f(&b, 1), SEQ(enable_order_hint));
	if (SEQ(enable_order_hint)) {
		SAME(f(&b, 1), SEQ(enable_jnt_comp));
		SAME(f(&b, 1), 1);
	}
	SAME(f(&b, 2), 3);
	if (SEQ(enable_order_hint))
		SAME(f(&b, 3), va->order_hint_bits_minus_1);
	SAME(f(&b, 1), 1);
	SAME(f(&b, 1), SEQ(enable_cdef));
	SAME(f(&b, 1), 1);
	SAME(f(&b, 1), va->bit_depth_idx);
	SAME(f(&b, 2), 0);
	SAME(f(&b, 1), SEQ(color_range));
	SAME(f(&b, 2), 0);
	SAME(f(&b, 1), 1);
	SAME(f(&b, 1), SEQ(film_grain_params_present));
	SAME(f(&b, 1), 1);
	CHECK(b.at <= b.len && b.len - b.at < 8);
}

static int read_tile_log2(struct bits *b, int from, int to)
{
	while (from < to && f(b, 1))
		from++;
	return from;
}

static int log2_up(int block, int target)
{
	int k = 0;

	while (block << k < target)
		k++;
	return k;
}

/* The starts of the tiles in superblocks, by 5.9.15 */
static void read_tiles(struct bits *b, const VADecPictureParameterBufferAV1 *va, int cols, int rows)
{
	int width = SEQ(use_128x128_superblock) ? 32 : 64, area = width * width * 9 / 16, i, n, at, size, widest = 0;
	int min_cols = log2_up(width, cols), min = log2_up(area, rows * cols), log2_cols, log2_rows;

	if (min < min_cols)
		min = min_cols;
	SAME(f(b, 1), PIC(uniform_tile_spacing_flag));
	if (PIC(uniform_tile_spacing_flag)) {
		log2_cols = read_tile_log2(b, min_cols, log2_up(1, cols < 64 ? cols : 64));
		size = (cols + (1 << log2_cols) - 1) >> log2_cols;
		SAME((cols + size - 1) / size, va->tile_cols);
		log2_rows = read_tile_log2(b, min > log2_cols ? min - log2_cols : 0, log2_up(1, rows < 64 ? rows : 64));
		size = (rows + (1 << log2_rows) - 1) >> log2_rows;
		SAME((rows + size - 1) / size, va->tile_rows);
	} else {
		for (n = at = 0; at < cols; n++, at += size) {
			size = 1 + ns(b, cols - at < width ? cols - at : width);
			if (n < va->tile_cols - 1)
				SAME(size, va->width_in_sbs_minus_1[n] + 1);
			if (size > widest)
				widest = size;
		}
		SAME(n, va->tile_cols);
		area = min ? (rows * cols) >> (min + 1) : rows * cols;
		i = area / widest > 1 ? area / widest : 1;
		for (n = at = 0; at < rows; n++, at += size) {
			size = 1 + ns(b, rows - at < i ? rows - at : i);
			if (n < va->tile_rows - 1)
				SAME(size, va->height_in_sbs_minus_1[n] + 1);
		}
		SAME(n, va->tile_rows);
		log2_cols = log2_up(1, va->tile_cols);
		log2_rows = log2_up(1, va->tile_rows);
	}
	if (log2_cols + log2_rows) {
		SAME(f(b, log2_cols + log2_rows), va->context_update_tile_id);
		SAME(f(b, 2), 3);
	}
}

static int read_delta_q(struct bits *b)
{
	return f(b, 1) ? su(b, 7) : 0;
}

/* decode_signed_subexp_with_ref() with the inverse recentering of 5.9.28 */
static int read_near(struct bits *b, int low, int high, int r)
{
	int mx = high - low, i = 0, mk = 0, k = 3, b2, a, v, flip;

	r -= low;
	for (;;) {
		b2 = i ? k + i - 1 : k;
		a = 1 << b2;
		if (mx <= mk + 3 * a) {
			v = ns(b, mx - mk) + mk;
			break;
		}
		if (!f(b, 1)) {
			v = f(b, b2) + mk;
			break;
		}
		i++;
		mk += a;
	}
	flip = r * 2 > mx;
	if (flip)
		r = mx - 1 - r;
	if (v <= 2 * r)
		v = v & 1 ? r - ((v + 1) >> 1) : r + (v >> 1);
	return (flip ? mx - 1 - v : v) + low;
}

static void read_motion(struct bits *b, const VADecPictureParameterBufferAV1 *va, const struct av1_slot *prev)
{
	int ref, i;

	for (ref = 0; ref < 7; ref++) {
		const VAWarpedMotionParamsAV1 *wm = &va->wm[ref];
		int32_t gm[6] = { 0, 0, 1 << 16, 0, 0, 1 << 16 };
		int type = f(b, 1) ? f(b, 1) ? 2 : f(b, 1) ? 1 : 3 : 0;

		SAME(type, wm->wmtype);
		for (i = type == 2 ? 2 : type == 3 ? 2 : 6; i < (type == 2 ? 4 : 6); i++) {
			int one = i == 2 || i == 5 ? 1 << 16 : 0, old = prev ? prev->gm[ref][i] : one;

			gm[i] = (read_near(b, -(1 << 12), (1 << 12) + 1, (old >> 1) - (one >> 1)) * 2) + one;
		}
		if (type == 2) {
			gm[4] = -gm[3];
			gm[5] = gm[2];
		}
		for (i = 0; type && i < 2; i++) {
			int low = type == 1 && !PIC(allow_high_precision_mv);
			int abs_bits = type == 1 ? 9 - low : 12, shift = type == 1 ? 13 + low : 10;
			int old = prev ? prev->gm[ref][i] : 0;

			gm[i] = read_near(b, -(1 << abs_bits), (1 << abs_bits) + 1, old >> shift) * (1 << shift);
		}
		for (i = 0; type && i < 6; i++)
			SAME(gm[i], type == 1 && i > 1 ? (i % 3 == 2) << 16 : wm->wmmat[i]);
	}
}

static void read_grain(struct bits *b, const VADecPictureParameterBufferAV1 *va)
{
	const VAFilmGrainStructAV1 *g = &va->film_grain_info;
	int i, n, lag, from_luma, cb = 0, cr = 0;

	SAME(f(b, 1), g->film_grain_info_fields.bits.apply_grain);
	if (!g->film_grain_info_fields.bits.apply_grain)
		return;
	SAME(f(b, 16), g->grain_seed);
	if (PIC(frame_type) == 1)
		SAME(f(b, 1), 1);
	SAME(n = f(b, 4), g->num_y_points);
	for (i = 0; i < n; i++) {
		SAME(f(b, 8), g->point_y_value[i]);
		SAME(f(b, 8), g->point_y_scaling[i]);
	}
	SAME(from_luma = f(b, 1), g->film_grain_info_fields.bits.chroma_scaling_from_luma);
	if (!from_luma && n) {
		SAME(cb = f(b, 4), g->num_cb_points);
		for (i = 0; i < cb; i++) {
			SAME(f(b, 8), g->point_cb_value[i]);
			SAME(f(b, 8), g->point_cb_scaling[i]);
		}
		SAME(cr = f(b, 4), g->num_cr_points);
		for (i = 0; i < cr; i++) {
			SAME(f(b, 8), g->point_cr_value[i]);
			SAME(f(b, 8), g->point_cr_scaling[i]);
		}
	}
	SAME(f(b, 2), g->film_grain_info_fields.bits.grain_scaling_minus_8);
	SAME(lag = f(b, 2), g->film_grain_info_fields.bits.ar_coeff_lag);
	lag = 2 * lag * (lag + 1);
	for (i = 0; n && i < lag; i++)
		SAME((int)f(b, 8) - 128, g->ar_coeffs_y[i]);
	lag += n > 0;
	for (i = 0; (from_luma || cb) && i < lag; i++)
		SAME((int)f(b, 8) - 128, g->ar_coeffs_cb[i]);
	for (i = 0; (from_luma || cr) && i < lag; i++)
		SAME((int)f(b, 8) - 128, g->ar_coeffs_cr[i]);
	SAME(f(b, 2), g->film_grain_info_fields.bits.ar_coeff_shift_minus_6);
	SAME(f(b, 2), g->film_grain_info_fields.bits.grain_scale_shift);
	if (cb) {
		SAME(f(b, 8), g->cb_mult);
		SAME(f(b, 8), g->cb_luma_mult);
		SAME(f(b, 9), g->cb_offset);
	}
	if (cr) {
		SAME(f(b, 8), g->cr_mult);
		SAME(f(b, 8), g->cr_luma_mult);
		SAME(f(b, 9), g->cr_offset);
	}
	SAME(f(b, 1), g->film_grain_info_fields.bits.overlap_flag);
	SAME(f(b, 1), g->film_grain_info_fields.bits.clip_to_restricted_range);
}

/* get_relative_dist() */
static int dist(const VADecPictureParameterBufferAV1 *va, int a, int b)
{
	int m = 1 << va->order_hint_bits_minus_1, d = a - b;

	return (d & (m - 1)) - (d & m);
}

/* Whether skip_mode_present is in the header: by order hints, each compared with the current one */
static bool skip_mode(const VADecPictureParameterBufferAV1 *va, const struct av1_slot *slots, const int *ref)
{
	int i, d, near = -1000, back = 0, far = 0;

	if (!SEQ(enable_order_hint) || !MODE(reference_select))
		return false;
	for (i = 0; i < 7; i++) {
		d = dist(va, slots[ref[i]].order_hint, va->order_hint);
		if (d < 0 && d > near)
			near = d;
		back |= d > 0;
	}
	for (i = 0; i < 7; i++)
		far |= dist(va, slots[ref[i]].order_hint, va->order_hint + near) < 0;
	return near > -1000 && (back || far);
}

static void read_frame(const struct av1_pic *a, const struct av1_slot *slots, unsigned int refresh, bool show,
		       const uint8_t *p, size_t len)
{
	static const uint8_t seg_bits[8] = { 8, 6, 6, 6, 6, 3, 0, 0 }, lr_type[4] = { 0, 3, 1, 2 };
	const VADecPictureParameterBufferAV1 *va = &a->va;
	const uint8_t *end = p + len;
	int type, i, j, hints, resilient, sct, integer_mv, intrabc = 0, superres, primary = 7, w, h, ref[7], shift;
	bool intra, lossless = true;
	struct bits b;

	SAME(obu(&p, end, &b), 6);
	CHECK(p == end);
	hints = SEQ(enable_order_hint) ? va->order_hint_bits_minus_1 + 1 : 0;
	SAME(f(&b, 1), 0);
	type = f(&b, 2);
	SAME(type, PIC(frame_type) == 0 && refresh != 255 ? 2 : PIC(frame_type));
	intra = type == 0 || type == 2;
	SAME(f(&b, 1), show);
	if (!show)
		SAME(f(&b, 1), 1);
	resilient = type == 3 || (type == 0 && show) ? 1 : f(&b, 1);
	if (PIC(frame_type) == 1 || PIC(frame_type) == 2)
		SAME(resilient, PIC(error_resilient_mode));
	SAME(f(&b, 1), PIC(disable_cdf_update));
	SAME(sct = f(&b, 1), PIC(allow_screen_content_tools));
	integer_mv = sct ? f(&b, 1) : 0;
	if (intra)
		integer_mv = 1;
	else
		SAME(integer_mv, sct && PIC(force_integer_mv));
	if (type != 3)
		SAME(f(&b, 1), 0);
	SAME(f(&b, hints), va->order_hint);
	if (!intra && !resilient)
		SAME(primary = f(&b, 3), va->primary_ref_frame);
	SAME(type == 3 || (type == 0 && show) ? 255 : f(&b, 8), refresh);
	CHECK(type != 2 || refresh != 255);
	if ((!intra || refresh != 255) && resilient && hints)
		for (i = 0; i < 8; i++)
			SAME(f(&b, hints), slots[i].order_hint);
	if (!intra) {
		if (hints)
			SAME(f(&b, 1), 0);
		for (i = 0; i < 7; i++) {
			ref[i] = f(&b, 3);
			CHECK(slots[ref[i]].id == a->map[va->ref_frame_idx[i]]);
		}
	}
	w = va->frame_width_minus1 + 1;
	h = va->frame_height_minus1 + 1;
	if (type == 3) {	/* as many bits as in the sequence header */
		for (i = 1; (w - 1) >> i; i++)
			;
		SAME(f(&b, i), w - 1);
		for (i = 1; (h - 1) >> i; i++)
			;
		SAME(f(&b, i), h - 1);
	}
	SAME(superres = f(&b, 1), PIC(use_superres));
	if (superres) {
		SAME(i = f(&b, 3) + 9, va->superres_scale_denominator);
		w = (w * 8 + i / 2) / i;
	}
	SAME(f(&b, 1), 0);
	if (intra) {
		if (sct && !superres)
			SAME(intrabc = f(&b, 1), PIC(allow_intrabc));
	} else {
		if (!integer_mv)
			SAME(f(&b, 1), PIC(allow_high_precision_mv));
		SAME(f(&b, 1) ? 4 : f(&b, 2), va->interp_filter);
		SAME(f(&b, 1), PIC(is_motion_mode_switchable));
		if (!resilient && hints)
			SAME(f(&b, 1), PIC(use_ref_frame_mvs));
	}
	if (!PIC(disable_cdf_update))
		SAME(f(&b, 1), PIC(disable_frame_end_update_cdf));

	shift = SEQ(use_128x128_superblock) ? 128 : 64;
	read_tiles(&b, va, (w + shift - 1) / shift, (h + shift - 1) / shift);

	SAME(f(&b, 8), va->base_qindex);
	SAME(read_delta_q(&b), va->y_dc_delta_q);
	i = f(&b, 1);
	SAME(read_delta_q(&b), va->u_dc_delta_q);
	SAME(read_delta_q(&b), va->u_ac_delta_q);
	SAME(i ? read_delta_q(&b) : va->u_dc_delta_q, va->v_dc_delta_q);
	SAME(i ? read_delta_q(&b) : va->u_ac_delta_q, va->v_ac_delta_q);
	SAME(f(&b, 1), va->qmatrix_fields.bits.using_qmatrix);
	if (va->qmatrix_fields.bits.using_qmatrix) {
		SAME(f(&b, 4), va->qmatrix_fields.bits.qm_y);
		SAME(f(&b, 4), va->qmatrix_fields.bits.qm_u);
		SAME(f(&b, 4), va->qmatrix_fields.bits.qm_v);
	}

	SAME(i = f(&b, 1), va->seg_info.segment_info_fields.bits.enabled);
	if (i && primary != 7) {
		SAME(i = f(&b, 1), va->seg_info.segment_info_fields.bits.update_map);
		if (i)
			SAME(f(&b, 1), va->seg_info.segment_info_fields.bits.temporal_update);
		SAME(f(&b, 1), 1);
	}
	for (i = 0; i < 8; i++) {
		int q = va->base_qindex;

		for (j = 0; va->seg_info.segment_info_fields.bits.enabled && j < 8; j++) {
			int on = f(&b, 1), v = 0;

			SAME(on, va->seg_info.feature_mask[i] >> j & 1);
			if (on)
				SAME(v = j < 5 ? su(&b, seg_bits[j] + 1) : (int)f(&b, seg_bits[j]),
				     va->seg_info.feature_data[i][j]);
			if (!j)
				q += v;
		}
		if (q > 0 || va->y_dc_delta_q || va->u_dc_delta_q || va->u_ac_delta_q || va->v_dc_delta_q ||
		    va->v_ac_delta_q)
			lossless = false;
	}

	if (va->base_qindex && ({ SAME(i = f(&b, 1), MODE(delta_q_present_flag)); i; })) {
		SAME(f(&b, 2), MODE(log2_delta_q_res));
		if (!intrabc) {
			SAME(i = f(&b, 1), MODE(delta_lf_present_flag));
			if (i) {
				SAME(f(&b, 2), MODE(log2_delta_lf_res));
				SAME(f(&b, 1), MODE(delta_lf_multi));
			}
		}
	}

	if (!lossless && !intrabc) {
		SAME(i = f(&b, 6), va->filter_level[0]);
		SAME(j = f(&b, 6), va->filter_level[1]);
		if (i || j) {
			SAME(f(&b, 6), va->filter_level_u);
			SAME(f(&b, 6), va->filter_level_v);
		}
		SAME(f(&b, 3), va->loop_filter_info_fields.bits.sharpness_level);
		SAME(i = f(&b, 1), va->loop_filter_info_fields.bits.mode_ref_delta_enabled);
		if (i) {
			SAME(f(&b, 1), 1);
			for (i = 0; i < 8; i++)
				SAME(f(&b, 1) ? su(&b, 7) : 99, va->ref_deltas[i]);
			for (i = 0; i < 2; i++)
				SAME(f(&b, 1) ? su(&b, 7) : 99, va->mode_deltas[i]);
		}
		if (SEQ(enable_cdef)) {
			SAME(f(&b, 2), va->cdef_damping_minus_3);
			SAME(j = f(&b, 2), va->cdef_bits);
			for (i = 0; i < 1 << j; i++) {
				SAME(f(&b, 6), va->cdef_y_strengths[i]);
				SAME(f(&b, 6), va->cdef_uv_strengths[i]);
			}
		}
	}
	if ((!lossless || superres) && !intrabc) {
		int y = lr_type[f(&b, 2)], u = lr_type[f(&b, 2)], v = lr_type[f(&b, 2)];

		SAME(y, va->loop_restoration_fields.bits.yframe_restoration_type);
		SAME(u, va->loop_restoration_fields.bits.cbframe_restoration_type);
		SAME(v, va->loop_restoration_fields.bits.crframe_restoration_type);
		if (y || u || v) {
			i = f(&b, 1);
			if (SEQ(use_128x128_superblock))
				i++;
			else if (i)
				i += f(&b, 1);
			SAME(i, va->loop_restoration_fields.bits.lr_unit_shift);
			if (u || v)
				SAME(f(&b, 1), va->loop_restoration_fields.bits.lr_uv_shift);
		}
	}
	if (!lossless)
		SAME(f(&b, 1) ? 2 : 1, va->mode_control_fields.bits.tx_mode);
	if (!intra)
		SAME(f(&b, 1), MODE(reference_select));
	if (!intra && skip_mode(va, slots, ref))
		SAME(f(&b, 1), MODE(skip_mode_present));
	if (!intra && !resilient)
		SAME(f(&b, 1), PIC(allow_warped_motion));
	SAME(f(&b, 1), MODE(reduced_tx_set_used));
	if (!intra)
		read_motion(&b, va, primary == 7 ? NULL : &slots[ref[primary]]);
	if (SEQ(film_grain_params_present)) {
		if (show)
			read_grain(&b, va);
		else
			SAME(f(&b, 1), 0);
	}
	while (b.at % 8)
		SAME(f(&b, 1), 0);
	if (va->tile_cols * va->tile_rows > 1)
		SAME(f(&b, 8), 0);
	SAME(b.len - b.at, a->len * 8);
	CHECK(b.at <= b.len && !memcmp(b.p + b.at / 8, a->tiles, a->len));
}

/* Random pictures that a stream could have */

static void random_sequence(VADecPictureParameterBufferAV1 *va)
{
	fill(va, sizeof(*va));
	va->profile = 0;
	va->bit_depth_idx = rnd(2);
	SEQ(mono_chrome) = 0;
	SEQ(subsampling_x) = SEQ(subsampling_y) = 1;
	SEQ(enable_order_hint) = rnd(8) > 0;
	va->order_hint_bits_minus_1 = SEQ(enable_order_hint) ? 5 + rnd(3) : 0;
	va->frame_width_minus1 = rnd(rnd(2) ? 4096 : 200);
	va->frame_height_minus1 = rnd(rnd(2) ? 2176 : 200);
	va->anchor_frames_num = 0;
	PIC(large_scale_tile) = 0;
}

/* Tiles of random or of equal sizes, for the size after the scaling */
static void random_tiles(VADecPictureParameterBufferAV1 *va, int w)
{
	int sb = SEQ(use_128x128_superblock) ? 128 : 64, cols = (w + sb - 1) / sb, i, n, at, size, max, widest = 0;
	int rows = (va->frame_height_minus1 + sb) / sb, min_cols = log2_up(4096 / sb, cols), min;

	min = log2_up(4096 * 2304 / sb / sb, rows * cols);
	if (min < min_cols)
		min = min_cols;
	if (PIC(uniform_tile_spacing_flag)) {
		n = min_cols + rnd(log2_up(1, cols < 64 ? cols : 64) - min_cols + 1);
		size = (cols + (1 << n) - 1) >> n;
		va->tile_cols = (cols + size - 1) / size;
		min = min > n ? min - n : 0;
		n = min + rnd(log2_up(1, rows < 64 ? rows : 64) - min + 1);
		size = (rows + (1 << n) - 1) >> n;
		va->tile_rows = (rows + size - 1) / size;
	} else {
		for (n = at = 0; at < cols; at += size, n++) {
			max = cols - at < 4096 / sb ? cols - at : 4096 / sb;
			size = 1 + rnd(max);
			va->width_in_sbs_minus_1[n % 63] = size - 1;
			if (size > widest)
				widest = size;
		}
		va->tile_cols = n;
		i = (min ? rows * cols >> (min + 1) : rows * cols) / widest;
		for (n = at = 0; at < rows; at += size, n++) {
			max = rows - at < (i ? i : 1) ? rows - at : (i ? i : 1);
			size = 1 + rnd(max);
			va->height_in_sbs_minus_1[n % 63] = size - 1;
		}
		va->tile_rows = n;
	}
	va->context_update_tile_id = rnd(va->tile_cols * va->tile_rows);
}

static void random_motion(VADecPictureParameterBufferAV1 *va)
{
	int ref, i;

	for (ref = 0; ref < 7; ref++) {
		VAWarpedMotionParamsAV1 *wm = &va->wm[ref];
		int low = !PIC(allow_high_precision_mv), n = rnd(3) ? 100 : 4096;

		wm->wmtype = rnd(4);
		for (i = 2; i < 6; i++)
			wm->wmmat[i] = (rnd(2 * n + 1) - n) * 2 + (i % 3 == 2 ? 1 << 16 : 0);
		if (wm->wmtype == 2) {
			wm->wmmat[4] = -wm->wmmat[3];
			wm->wmmat[5] = wm->wmmat[2];
		}
		for (i = 0; i < 2; i++)
			wm->wmmat[i] = wm->wmtype == 1 ? (rnd((512 >> low) * 2 + 1) - (512 >> low)) * (1 << (13 + low)) :
				       (rnd(2 * n + 1) - n) * 1024;
	}
}

static void random_picture(VADecPictureParameterBufferAV1 *va, const VADecPictureParameterBufferAV1 *seq)
{
	static const uint8_t seg_bits[8] = { 8, 6, 6, 6, 6, 3, 0, 0 };
	VAFilmGrainStructAV1 *g = &va->film_grain_info;
	int i, j, w, any = 0;

	fill(va, sizeof(*va));
	va->profile = 0;
	va->bit_depth_idx = seq->bit_depth_idx;
	va->seq_info_fields.value = seq->seq_info_fields.value;
	va->order_hint_bits_minus_1 = seq->order_hint_bits_minus_1;
	va->frame_width_minus1 = seq->frame_width_minus1;
	va->frame_height_minus1 = seq->frame_height_minus1;
	va->anchor_frames_num = 0;
	PIC(large_scale_tile) = 0;
	va->order_hint = SEQ(enable_order_hint) ? rnd(2 << va->order_hint_bits_minus_1) : 0;
	va->primary_ref_frame = rnd(8);
	va->interp_filter = rnd(5);
	va->superres_scale_denominator = 9 + rnd(8);
	for (i = 0; i < 7; i++)
		va->ref_frame_idx[i] = rnd(8);
	w = va->frame_width_minus1 + 1;
	if (PIC(use_superres))
		w = (w * 8 + va->superres_scale_denominator / 2) / va->superres_scale_denominator;
	random_tiles(va, w);

	if (rnd(4) == 0)
		va->base_qindex = 0;
#define DELTA (rnd(3) ? 0 : rnd(128) - 64)
	va->y_dc_delta_q = DELTA;
	va->u_dc_delta_q = DELTA;
	va->u_ac_delta_q = DELTA;
	va->v_dc_delta_q = rnd(2) ? va->u_dc_delta_q : DELTA;
	va->v_ac_delta_q = rnd(2) ? va->u_ac_delta_q : DELTA;
	for (i = 0; i < 8; i++)
		for (j = 0; j < 8; j++) {
			int max = (1 << seg_bits[j]) - 1;

			va->seg_info.feature_data[i][j] = j < 5 ? rnd(2 * max + 1) - max : rnd(max + 1);
		}
	for (i = 0; i < 10; i++)
		*(i < 8 ? &va->ref_deltas[i] : &va->mode_deltas[i - 8]) = rnd(128) - 64;
	va->filter_level[0] = rnd(3) ? rnd(64) : 0;
	va->filter_level[1] = rnd(3) ? rnd(64) : 0;
	va->filter_level_u = rnd(64);
	va->filter_level_v = rnd(64);
	va->cdef_damping_minus_3 = rnd(4);
	va->cdef_bits = rnd(4);
	for (i = 0; i < 8; i++) {
		va->cdef_y_strengths[i] = rnd(64);
		va->cdef_uv_strengths[i] = rnd(64);
	}
	va->loop_restoration_fields.bits.lr_unit_shift = SEQ(use_128x128_superblock) ? 1 + rnd(2) : rnd(3);
	MODE(tx_mode) = 1 + rnd(2);
	MODE(skip_mode_present) = 0;
	random_motion(va);

	g->num_y_points = rnd(15);
	any = !g->num_y_points || g->film_grain_info_fields.bits.chroma_scaling_from_luma;
	g->num_cb_points = any ? 0 : rnd(11);
	g->num_cr_points = any ? 0 : rnd(11);
	g->cb_offset = rnd(512);
	g->cr_offset = rnd(512);
}

/*
 * Streams: what the stream keeps in its slots is random, and only the map of
 * the next picture tells. This does what the driver does with the pictures.
 */
static void test_streams(void)
{
	static uint8_t out[8192], tiles[64];
	int round, n, i;
	unsigned int held = 0, twice = 0, frames = 0;

	for (round = 0; round < 400; round++) {
		VADecPictureParameterBufferAV1 seq;
		struct av1_slot slots[AV1_SLOTS] = { 0 };
		struct av1_pic pic[2] = { 0 }, *a = &pic[0], *last = &pic[1], *t;
		uint64_t map[AV1_SLOTS] = { 0 }, id = 0;
		int state = 0, wait = rnd(3);	/* 1: held back, 2: decoded without being kept */
		const char *why = "";
		size_t len;

		random_sequence(&seq);
		for (n = 0; n < 60; n++) {
			unsigned int refresh, keep;

			random_picture(&a->va, &seq);
			a->tiles = tiles;
			a->len = 1 + rnd(sizeof(tiles));
			fill(tiles, a->len);
			a->va.pic_info_fields.bits.frame_type = !n ? 0 : rnd(20) ? 1 : rnd(4);
			if (!n)
				a->va.pic_info_fields.bits.show_frame = rnd(4) > 0;
			a->id = ++id;
			memcpy(a->map, map, sizeof(map));
			if (!a->va.pic_info_fields.bits.frame_type && a->va.pic_info_fields.bits.show_frame)
				memset(a->map, 0, sizeof(map));

			/* The picture before this one */
			refresh = av1_kept(last, a, slots);
			if (state == 1 || (state == 2 && refresh)) {
				len = av1_frame(last, slots, refresh, state == 1, out, sizeof(out), &why);
				if (!len)
					printf("refused: %s\n", why);
				CHECK(len);
				read_frame(last, slots, refresh, state == 1, out, len);
				av1_store(last, slots, refresh);
				twice += state == 2;
			}
			state = 0;
			for (i = 0; i < AV1_SLOTS; i++) {
				int k;

				for (k = 0; k < AV1_SLOTS && slots[k].id != a->map[i]; k++)
					;
				CHECK(!a->map[i] || k < AV1_SLOTS);
			}

			refresh = av1_room(a, slots);
			if (!n || (!a->va.pic_info_fields.bits.frame_type && a->va.pic_info_fields.bits.show_frame)) {
				CHECK(av1_starts(a));
				SAME(refresh, ALL_SLOTS);
				len = av1_sequence(&a->va, out, sizeof(out), &why);
				CHECK(len);
				read_sequence(&a->va, out, len);
			}
			len = av1_frame(a, slots, refresh, true, out, sizeof(out), &why);
			if (!len)
				printf("refused: %s\n", why);
			CHECK(len);
			read_frame(a, slots, refresh, true, out, len);
			CHECK(!av1_frame(a, slots, refresh, true, out, len - 1, &why));
			frames++;
			if (refresh) {
				av1_store(a, slots, refresh);
			} else {
				held++;
				state = wait == 0 || (wait == 1 && rnd(2)) ? 1 : 2;
			}

			keep = a->va.pic_info_fields.bits.frame_type == 3 || av1_starts(a) ? ALL_SLOTS :
			       rnd(4) ? 1 << rnd(8) : rnd(3) ? rnd(255) : 0;
			for (i = 0; i < AV1_SLOTS; i++)
				if (keep >> i & 1)
					map[i] = a->id;
			t = a;
			a = last;
			last = t;
		}
	}
	CHECK(held > frames / 10 && twice > frames / 50);
}

/* What the decoder does not take has to be refused, not written wrong */
static void test_refused(void)
{
	static uint8_t out[4096], tiles[1];
	VADecPictureParameterBufferAV1 seq;
	struct av1_slot slots[AV1_SLOTS] = { 0 };
	struct av1_pic good = { .tiles = tiles, .len = 1, .id = 9 }, a;
	const char *why;
	int i;

	do {
		random_sequence(&seq);
	} while (seq.frame_width_minus1 < 256 || !seq.seq_info_fields.fields.enable_order_hint);
	random_picture(&good.va, &seq);
	good.va.pic_info_fields.bits.frame_type = 1;
	good.va.pic_info_fields.bits.error_resilient_mode = 0;
	good.va.pic_info_fields.bits.use_superres = 0;
	good.va.pic_info_fields.bits.uniform_tile_spacing_flag = 1;
	good.va.base_qindex = 100;
	good.va.tile_cols = good.va.tile_rows = 1;
	good.va.context_update_tile_id = 0;
	good.va.seg_info.segment_info_fields.bits.enabled = 0;
	good.va.wm[0].wmtype = VAAV1TransformationAffine;
	av1_store(&good, slots, ALL_SLOTS);
	for (i = 0; i < AV1_SLOTS; i++)
		slots[i].id = good.map[i] = i + 1;
#define REFUSED(change) do { \
	a = good; \
	change; \
	why = NULL; \
	CHECK(!av1_frame(&a, slots, 1, true, out, sizeof(out), &why)); \
	CHECK(why); \
} while (0)
	CHECK(av1_frame(&good, slots, 1, true, out, sizeof(out), &why));
	REFUSED(a.va.profile = 1);
	REFUSED(a.va.bit_depth_idx = 2);
	REFUSED(a.va.seq_info_fields.fields.mono_chrome = 1);
	REFUSED(a.va.seq_info_fields.fields.subsampling_y = 0);
	REFUSED(a.va.pic_info_fields.bits.large_scale_tile = 1);
	REFUSED(a.va.frame_width_minus1 = 4096);
	REFUSED(a.va.frame_height_minus1 = 2176);
	REFUSED(a.va.order_hint_bits_minus_1 = 8);
	REFUSED(a.va.ref_frame_idx[3] = 8);
	REFUSED(a.map[a.va.ref_frame_idx[6]] = 0);
	REFUSED(a.map[a.va.ref_frame_idx[6]] = 77);
	REFUSED(a.va.primary_ref_frame = 8);
	REFUSED(a.va.interp_filter = 5);
	REFUSED(a.va.tile_cols = 0);
	REFUSED(a.va.tile_rows = 64);
	REFUSED(a.va.context_update_tile_id = 2; a.va.tile_cols = 2);
	REFUSED(a.va.y_dc_delta_q = 64);
	REFUSED(a.va.filter_level[0] = 64);
	REFUSED(a.va.wm[0].wmmat[3] = 1);
	REFUSED(a.va.wm[0].wmmat[2] = 1 << 20);
	REFUSED(a.va.wm[0].wmtype = 4);
	REFUSED(a.va.mode_control_fields.bits.skip_mode_present = 1);	/* all references have its own order hint */
	REFUSED(a.va.pic_info_fields.bits.use_superres = 1; a.va.superres_scale_denominator = 8);
}

/* Noise must stay in the buffers */
static void test_noise(void)
{
	int n, k;

	for (n = 0; n < 100000; n++) {
		size_t cap = rnd(3) ? 4096 : rnd(400), len;
		uint8_t *out = malloc(cap + !cap), tiles[32];
		VADecPictureParameterBufferAV1 seq;
		struct av1_slot slots[AV1_SLOTS];
		struct av1_pic a = { .tiles = tiles, .id = 1 + rnd(9) }, b;
		const char *why = NULL;

		if (!out)
			exit(1);
		fill(tiles, sizeof(tiles));
		a.len = rnd(sizeof(tiles) + 1);
		random_sequence(&seq);
		random_picture(&a.va, &seq);
		if (n % 8 == 0)
			fill(&a.va, sizeof(a.va));
		for (k = 0; k < n % 4; k++)
			((uint8_t *)&a.va)[rnd(sizeof(a.va))] = rand() >> 7;
		fill(slots, sizeof(slots));
		for (k = 0; k < AV1_SLOTS; k++) {
			slots[k].id = rnd(9);
			a.map[k] = rnd(9);
		}
		b = a;
		b.map[rnd(8)] = a.id;
		len = av1_sequence(&a.va, out, cap, &why);
		CHECK(len <= cap && (len || why));
		why = NULL;
		len = av1_frame(&a, slots, rnd(256), rnd(2), out, cap, &why);
		CHECK(len <= cap && (len || why));
		av1_room(&a, slots);
		av1_store(&a, slots, av1_kept(&a, &b, slots));
		free(out);
	}
}

int main(void)
{
	test_streams();
	test_refused();
	test_noise();
	if (failures) {
		printf("%d checks failed\n", failures);
		return 1;
	}
	puts("ok");
	return 0;
}
