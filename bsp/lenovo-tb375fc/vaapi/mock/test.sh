#!/bin/bash
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: MIT
#
# Decodes streams of every codec through the VA-API driver with ffmpeg and compares each frame with a software
# decoder. The decoder behind the driver is mock-vdec.c, so this needs no tablet. The ways for each stream:
#   plain   the surface gets its memory from the decoder (Firefox, ffmpeg)
#   own     the memory of the surface is exported before the first picture (Chromium)
#   again   the same, and the exported memory comes back as another surface (Chromium after a change of the stream)
#   copy    the same, with a decoder that lays its frames out larger than expected
#   small   the same, smaller than expected
#   turns   plain, and another context takes the decoder again and again (a second video while the first is paused)
#   owntrn  the same with exported memory
#   soft    the other context keeps the decoder for some pictures: the driver goes on in software and comes back
#   ownsft  the same with exported memory
#   other   as turns, and another program has the decoder at some of the starts
#   idle    the program rests, and the driver gives its session back by itself
#   dark    the same, and then the built-in screen is off for some pictures: no session may begin
#   late    only HEVC: the other context has the decoder already when the program starts
# usage: mock/test.sh [folder for streams]	needs ffmpeg with encoders, libavcodec-dev, libdrm-dev, libva-dev
# JOBS=4 runs at most 4 at a time, ONLY=hevc only the streams whose name begins so.
# With REAL=1 it uses the real decoder: the streams have to be there, and "copy" is forced in the driver.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
v=${1:-/tmp/mock-streams}
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
mkdir -p "$v" "$t/dri"
make -s -C "$here/.." mt6897_vdec_drv_video.so mock
cp "$here/../mt6897_vdec_drv_video.so" "$t/dri/panthor_drv_video.so"
export LIBVA_DRIVERS_PATH=$t/dri LIBVA_MESSAGING_LEVEL=1 MOCK_LOG=1 MT6897_VA_DEBUG=${MT6897_VA_DEBUG:-}

make_stream() {	# <file> <size> <frames> <encoder options...>
	local f=$1 size=$2 n=$3
	shift 3
	[ -s "$v/$f" ] && return
	SVT_LOG=1 ffmpeg -v error -nostdin -f lavfi -i "testsrc2=s=$size:r=30,noise=alls=8:allf=t" -frames:v "$n" -pix_fmt "${pix:-yuv420p}" "$@" \
		-threads 2 -y "$v/tmp-$f"
	mv "$v/tmp-$f" "$v/$f"
}
if [ -z "${REAL:-}" ]; then
	make_stream h264-base-720.mp4 1280x720 40 -c:v libx264 -profile:v baseline &
	make_stream h264-high-1080.mp4 1920x1080 40 -c:v libx264 -preset fast -bf 3 -g 15 &
	make_stream h264-854.mp4 854x480 60 -c:v libx264 -preset fast -bf 2 -slices 4 &
	make_stream hevc-1080.mp4 1920x1080 40 -c:v libx265 -preset ultrafast -bf 3 -x265-params log-level=none &
	make_stream hevc-opengop.mp4 1280x720 40 -c:v libx265 -preset ultrafast -x265-params log-level=none:open-gop=1:keyint=12:slices=2 &
	make_stream hevc-long.mp4 320x192 600 -c:v libx265 -preset ultrafast -bf 4 -x265-params log-level=none:keyint=100:min-keyint=100:open-gop=1 &
	pix=yuv420p10le make_stream hevc10-1080.mp4 1920x1080 40 -c:v libx265 -preset ultrafast -bf 3 -x265-params log-level=none &
	pix=yuv420p10le make_stream hevc10-opengop.mp4 1280x720 40 -c:v libx265 -preset fast -x265-params log-level=none:open-gop=1:keyint=12:slices=2:weightb=1 &
	pix=yuv420p10le make_stream vp9_10-720.webm 1280x720 60 -c:v libvpx-vp9 -profile:v 2 -deadline realtime -cpu-used 8 -b:v 2M &
	pix=yuv420p10le make_stream vp9_10-hidden.webm 640x360 60 -c:v libvpx-vp9 -profile:v 2 -deadline good -cpu-used 5 -b:v 500k -auto-alt-ref 1 -lag-in-frames 16 &
	pix=yuv420p10le make_stream av1_10-svt-720.mp4 1280x720 60 -c:v libsvtav1 -preset 11 -svtav1-params film-grain=0 &
	pix=yuv420p10le make_stream av1_10-tiles.mp4 1280x720 40 -c:v libaom-av1 -cpu-used 8 -b:v 2M -tiles 2x2 &
	pix=yuv420p10le make_stream av1_10-grain.mp4 640x360 40 -c:v libsvtav1 -preset 11 -svtav1-params film-grain=20 &
	make_stream vp9-720.webm 1280x720 60 -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -b:v 2M &
	make_stream vp9-hidden.webm 640x360 60 -c:v libvpx-vp9 -deadline good -cpu-used 5 -b:v 500k -auto-alt-ref 1 -lag-in-frames 16 &
	make_stream av1-svt-720.mp4 1280x720 60 -c:v libsvtav1 -preset 12 -svtav1-params film-grain=0 &
	make_stream av1-aom-360.mp4 640x360 60 -c:v libaom-av1 -cpu-used 8 -b:v 500k -lag-in-frames 16 &
	make_stream av1-tiles.mp4 1280x720 40 -c:v libaom-av1 -cpu-used 8 -b:v 2M -tiles 2x2 &
	make_stream av1-grain.mp4 640x360 40 -c:v libsvtav1 -preset 12 -svtav1-params film-grain=20 &
	wait
fi

one() {	# <file> <way>
	local f=$1 way=$2 pre=() env=() log="$t/$2-${1##*/}" hw=nv12 sw=yuv420p
	[[ ${f##*/} != *10-* ]] || { hw=p010le; sw=yuv420p10le; }
	[ -z "${REAL:-}" ] && pre=("$here/mock-vdec.so")
	case $way in plain|turns|soft|other|idle|dark|late) ;; *) pre+=("$here/export-first.so");; esac
	case $way in turns|owntrn) pre+=("$here/take-turns.so");; soft|ownsft) pre+=("$here/take-turns.so"); env=(TURNS_KEEP=9);; other) pre+=("$here/take-turns.so"); env=(MOCK_OTHER=,3,4,6,8,9,);; idle|dark) pre+=("$here/take-turns.so"); echo enabled >"$log.panel"; env=(TURNS_IDLE=1 MT6897_VA_REST=0 MT6897_VA_IDLE=15 MT6897_VA_PANEL="$log.panel"); [ "$way" = idle ] || env+=(TURNS_KEEP=9);; late) pre+=("$here/take-turns.so"); env=(TURNS_FIRST=1 TURNS=100000);; esac
	case $way in
	copy) [ -n "${REAL:-}" ] && env=(MT6897_VA_COPY=1) || env=(MOCK_ALIGN=192,96);;
	again) env=(EXPORT_AGAIN=1);;
	small) env=(MOCK_ALIGN=16,32);;
	esac
	local IFS=:
	if ! env "${env[@]}" LD_PRELOAD="${pre[*]}" timeout 50 ffmpeg -v error -nostdin -hwaccel vaapi -hwaccel_device /dev/dri/renderD128 \
		-hwaccel_output_format vaapi -i "$f" -vf hwdownload,format=$hw,format=$sw -fps_mode passthrough -f framemd5 "$log.hw" 2>"$log.err"; then
		echo "ffmpeg failed" >>"$log.err"
	fi
	if grep -q '^0' "$log.hw" 2>/dev/null && cmp -s <(grep -v '^#' "$log.hw") <(grep -v '^#' "$t/${f##*/}.sw") &&
		{ [[ ! $way =~ ^(turns|owntrn|soft|ownsft|other|idle|dark|late)$ ]] || grep -qE 'take-turns: [0-9]+ pictures, [1-9]' "$log.err"; } &&
		{ [[ ! $way =~ ^(idle|dark)$ ]] || grep -qE 'mock: sessions ([2-9]|[1-9][0-9])' "$log.err"; } &&
		{ [[ ! $way =~ ^(turns|owntrn|soft|ownsft)$ ]] || grep -q ' 0 refused' "$log.err"; } &&
		{ [[ $way =~ ^(plain|turns|soft|other|idle|dark|late)$ ]] || grep -qE 'export-first: [1-9][0-9]* pictures, 0 late, 0 moved, 0 errors' "$log.err"; } && ! grep -q "ffmpeg failed" "$log.err"; then
		echo "ok   $way ${f##*/} $(grep -oE 'memory [0-9]+, into own [0-9]+' "$log.err" || true) $(grep -oE '[0-9]+ turns, [0-9]+ refused' "$log.err" || true)"
	else
		echo "FAIL $way ${f##*/}: $(grep -c '^0' "$log.hw" 2>/dev/null) of $(grep -c '^0' "$t/${f##*/}.sw") frames"
		sed 's/^/       /' "$log.err" | head -8
	fi
}
for f in "$v"/*; do
	case $f in *10bit*|*interlaced*|*.log|*/tmp-*) continue;; esac
	[[ ${f##*/} == "${ONLY:-}"* ]] || continue
	sw=yuv420p; [[ ${f##*/} != *10-* ]] || sw=yuv420p10le
	ffmpeg -v error -nostdin -i "$f" -fps_mode passthrough -pix_fmt "$sw" -f framemd5 "$t/${f##*/}.sw" &
	files+=("$f")
done
wait
for f in "${files[@]}"; do
	for way in plain own again copy turns owntrn soft ownsft late ${REAL:-other idle dark small}; do
		[[ $way != late || ${f##*/} =~ ^(hevc|h265) ]] || continue
		[ "$way" != "${REAL:-}" ] || continue
		while [ -n "${JOBS:-}" ] && (($(jobs -rp | wc -l) >= JOBS)); do wait -n || true; done
		if [ -z "${REAL:-}" ]; then one "$f" $way & else one "$f" $way; fi	# the real decoder takes one at a time
	done
done >"$t/result"
wait
sort -k3 "$t/result"
! grep -q FAIL "$t/result"
