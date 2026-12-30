/* SPDX-License-Identifier: MIT */
/* SPDX-FileCopyrightText: 2026 buntOS contributors */
/*
 * A software decoder (libavcodec of the system) that takes over the stream of a
 * context when the hardware has gone to another one. See mt6897_soft.c.
 */
#ifndef MT6897_SOFT_H
#define MT6897_SOFT_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

struct soft;
struct AVFrame;

/* A decoder for a V4L2 stream format, or NULL and a reason */
struct soft *soft_open(uint32_t fourcc, const char **why);
void soft_close(struct soft *s);

/* Decode a part of the stream and return its frame (the last one, valid until the next call), or NULL if it shows none */
const struct AVFrame *soft_decode(struct soft *s, const uint8_t *data, size_t len);

/* Write a frame as NV12, or as P010 if @ten. Returns 0, or -1 if it does not fit or has another format */
int soft_write(const struct AVFrame *f, uint8_t *dst, uint32_t stride, uint32_t lines, bool ten);

#endif
