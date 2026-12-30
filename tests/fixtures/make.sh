#!/bin/sh
# Regenerates the tagged fixtures. Needs ffmpeg; the results are committed, so
# running the tests does not.
set -e
cd "$(dirname "$0")"
ffmpeg -v error -y -f lavfi -i color=red:s=16x16 -frames:v 1 cover.jpg
tags='-metadata title=Tone -metadata artist=Singer -metadata album=Tones -metadata album_artist=Band -metadata track=3/9 -metadata disc=1/2 -metadata genre=Rock -metadata date=1999'
src='-f lavfi -i sine=440:d=0.5:r=44100'
ffmpeg -v error -y $src $tags -c:a flac tone.flac
ffmpeg -v error -y $src $tags -c:a alac tone.m4a
ffmpeg -v error -y $src $tags -c:a libvorbis tone.ogg
ffmpeg -v error -y $src $tags -c:a libopus tone.opus
ffmpeg -v error -y $src -i cover.jpg -map 0 -map 1 $tags -c:a libmp3lame -c:v copy -disposition:v attached_pic tone.mp3
ffmpeg -v error -y $src $tags -c:a aac -b:a 128k tone-aac.m4a
ffmpeg -v error -y $src $tags -c:a pcm_s24le tone.wav
ffmpeg -v error -y $src $tags -c:a pcm_s16be tone.aiff

# What radio stations send: MPEG-TS and fragmented MP4 segments of HLS, bare
# AAC, and an Ogg stream that starts anew with each song.
ffmpeg -v error -y $src -c:a aac -b:a 64k -f mpegts tone.ts
ffmpeg -v error -y $src -c:a aac -b:a 64k -f adts tone.aac
ffmpeg -v error -y $src -c:a aac -b:a 64k -movflags +frag_keyframe+empty_moov+default_base_moof -f mp4 tone-frag.mp4
ffmpeg -v error -y -i tone.ogg -c copy -serial_offset 7 second.ogg
cat tone.ogg second.ogg > chained.ogg
rm second.ogg
