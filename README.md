# Afterglow for VioletOS

Standalone native on-device HLS H.264 + AAC streaming movie player for **VioletOS** (AArch64 / ARMv7 Moto G Pure `XT2163DL`).

## Highlights
- **4-thread ARMv8 NEON H.264 decode** with native 480p (`854×480`) 1:1 contiguous NEON YUV→BGRA conversion
- **Auto BT.709 / BT.601 + saturating NEON color pipeline** (accurate film color, zero bright-highlight wrap)
- **20-frame (~0.83 s) decoupled video buffer** with paired lip-synced audio and a dedicated 1.5 s audio writer thread
- **Single-socket sequential HLS prefetcher** with 2-segment RAM lookahead and overlapping split-audio segment spanning
- **Landscape widescreen playback** with L1-tiled 16×16 rotation and soft-clipped dialogue boost

## Building for VioletOS
Place into `$VIOLET_REPO/build/agent-workspace/apps/afterglow` (with static FFmpeg libs in `$VIOLET_REPO/build/ffmpeg-aarch64/out`) and run:
```sh
./build afterglow
```
