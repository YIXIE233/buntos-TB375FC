/* SPDX-License-Identifier: MIT */
/* SPDX-FileCopyrightText: 2026 buntOS contributors */
/*
 * AV1 headers, written from what VA-API carries of them. See mt6897_av1.c.
 */
#ifndef MT6897_AV1_H
#define MT6897_AV1_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <va/va.h>
#include <va/va_dec_av1.h>

#define AV1_SLOTS	8
/* Room for a temporal delimiter and a sequence header, or for the header of a frame */
#define AV1_HEAD_MAX	2048
/* Before each tile but the last */
#define AV1_TILE_SIZE	4

/* A picture as the application gave it */
struct av1_pic {
	VADecPictureParameterBufferAV1 va;
	uint64_t id;			/* a number of its own, never 0 */
	uint64_t map[AV1_SLOTS];	/* the numbers of the pictures in ref_frame_map, or 0 */
	uint8_t *tiles;			/* all of them, each but the last behind its size */
	size_t len, cap;
};

/* What the decoder keeps in one of its reference slots */
struct av1_slot {
	uint64_t id;
	uint8_t order_hint;
	int32_t gm[7][6];
};

/*
 * The functions that write return the number of bytes. They return 0 and say
 * why in @why when a value is out of range, when the decoder does not take
 * what the stream uses, and when @out is too small.
 */
size_t av1_sequence(const VADecPictureParameterBufferAV1 *va, uint8_t *out, size_t cap, const char **why);
size_t av1_frame(const struct av1_pic *p, const struct av1_slot *slots, unsigned int refresh, bool show,
		 uint8_t *out, size_t cap, const char **why);

/* The stream can begin with this picture: nothing after it needs an older one */
bool av1_starts(const struct av1_pic *p);
/* The slots a picture can go to, one bit each, or 0 when each holds a picture still in the map */
unsigned int av1_room(const struct av1_pic *p, const struct av1_slot *slots);
/* The slots the picture @p has gone to, seen from the picture after it, or 0 for none */
unsigned int av1_kept(const struct av1_pic *p, const struct av1_pic *next, const struct av1_slot *slots);
void av1_store(const struct av1_pic *p, struct av1_slot *slots, unsigned int refresh);

#endif
