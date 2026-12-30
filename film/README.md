# The film

25 seconds, made with [Bloodshot](https://github.com/anomalyco/bloodshot): the pictures and the sound are a Blood program, with no video, image or audio file as input.

| File | What it is |
|---|---|
| `film.mp4` | 1080p, 60 frames per second, with sound |
| `loop.webp` | the same film without sound, for the README |
| `axish.blood` | the program: scenes, drawing and soundtrack |

The numbers on screen are the ones in the main README. The fonts, Anton and OpenMono, come with Bloodshot, under the SIL Open Font License. axish is an independent project: the film is not from the makers of Blood.

## Render it again

From the root of this repository, with `ffmpeg` in the path and Bloodshot set up at commit `6f03018` (`scripts\windows-setup.ps1` on Windows).

```sh
git clone https://github.com/anomalyco/bloodshot
cp film/axish.blood bloodshot/src/examples/flagship/
cd bloodshot
./scripts/bloodshot build axish
./target/axish --preset master --no-verify -o master.mp4
ffmpeg -i master.mp4 -c:v libx264 -preset slow -crf 18 -pix_fmt yuv420p -c:a aac -b:a 160k -movflags +faststart ../film/film.mp4
ffmpeg -i master.mp4 -an -vf fps=30,scale=960:540:flags=lanczos,format=yuv420p -c:v libwebp_anim -quality 80 -compression_level 5 -loop 0 ../film/loop.webp
```

`--lint` reports only `clip`: the word BLOOD leaves the frame while it lands. That is intended, and `--no-verify` renders with it.
