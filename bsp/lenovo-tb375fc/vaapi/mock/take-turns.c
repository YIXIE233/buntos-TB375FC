// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 buntOS contributors
/*
 * Makes any VA-API program share the decoder: after every TURNS pictures (17) another context asks for the session,
 * as a second video in a browser does while the first is paused. The program must not notice anything: test.sh
 * compares its frames. Loaded with LD_PRELOAD. With TURNS_KEEP=<n> the other context keeps the session for n pictures,
 * as a second video that plays on: the driver then has to decode the first one in software. With TURNS_FIRST=1 the other
 * context is there before the program's one, and plays until picture 9. With TURNS_IDLE=1 there is no other context: the
 * program rests for 40 ms, and with TURNS_KEEP=<n> the built-in screen (MT6897_VA_PANEL) is off for the next n pictures.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <va/va.h>

#define REAL(name) ({ static __typeof__(name) *p_; if (!p_) p_ = dlsym(RTLD_NEXT, #name); p_; })

static VAConfigID config;
static VASurfaceID target;
static int width, height, inside;
static unsigned long pictures, turns, refused, back;
static VAContextID other;	/* it has the session until picture "back" */

__attribute__((destructor)) static void at_end(void)
{
	if (pictures)
		fprintf(stderr, "take-turns: %lu pictures, %lu turns, %lu refused\n", pictures, turns, refused);
}

static unsigned long number(const char *name, unsigned long otherwise)
{
	const char *e = getenv(name);

	return e ? strtoul(e, NULL, 10) : otherwise;
}

VAStatus vaCreateContext(VADisplay dpy, VAConfigID c, int w, int h, int flag, VASurfaceID *ids, int num, VAContextID *ctx)
{
	config = c;
	width = w;
	height = h;
	if (number("TURNS_FIRST", 0) && !turns &&
	    REAL(vaCreateContext)(dpy, c, w, h, flag, NULL, 0, &other) == VA_STATUS_SUCCESS) {
		turns = 1;
		back = 9;
		setenv("MT6897_VA_REST", "1000000", 1);
	}
	return REAL(vaCreateContext)(dpy, c, w, h, flag, ids, num, ctx);
}

VAStatus vaBeginPicture(VADisplay dpy, VAContextID ctx, VASurfaceID s)
{
	target = s;
	return REAL(vaBeginPicture)(dpy, ctx, s);
}

static void panel(const char *state)
{
	FILE *f = fopen(getenv("MT6897_VA_PANEL"), "r+");

	if (!f)
		abort();
	fputs(state, f);
	fclose(f);
}

VAStatus vaEndPicture(VADisplay dpy, VAContextID ctx)
{
	VAStatus st = REAL(vaEndPicture)(dpy, ctx);

	if (inside)
		return st;
	inside = 1;
	pictures++;
	if (number("TURNS_IDLE", 0)) {
		if (back && pictures >= back) {
			panel("enabled\n");
			back = 0;
		} else if (!back && !(pictures % number("TURNS", 17))) {
			vaSyncSurface(dpy, target);
			usleep(40000);
			turns++;
			if (number("TURNS_KEEP", 0)) {
				panel("disabled\n");
				back = pictures + number("TURNS_KEEP", 0);
			}
		}
	} else if (back && pictures >= back) {
		REAL(vaDestroyContext)(dpy, other);
		back = 0;
	} else if (!back && !(pictures % number("TURNS", 17))) {
		vaSyncSurface(dpy, target);
		/* The program's context is at rest now, and the other one plays from then on */
		setenv("MT6897_VA_REST", "0", 1);
		if (REAL(vaCreateContext)(dpy, config, width, height, VA_PROGRESSIVE, NULL, 0, &other) == VA_STATUS_SUCCESS) {
			back = pictures + number("TURNS_KEEP", 0);
			turns++;
			setenv("MT6897_VA_REST", "1000000", 1);
			if (back == pictures) {
				REAL(vaDestroyContext)(dpy, other);
				back = 0;
			}
		} else {
			refused++;
		}
	}
	inside = 0;
	return st;
}

VAStatus vaDestroyContext(VADisplay dpy, VAContextID ctx)
{
	if (back && !inside && !number("TURNS_IDLE", 0)) {
		REAL(vaDestroyContext)(dpy, other);
		back = 0;
	}
	return REAL(vaDestroyContext)(dpy, ctx);
}
