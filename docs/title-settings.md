# The title's own settings file, and the draws it decides

This page is about something the F1 menu does not touch: the title's own
`settings.xml`, in its storage under `<title id>/storage/settings/`. The layer's
presets change the resolution, the upscaler and the frame generation; the file
below changes **how much the title decides to draw**, which is a different lever and,
on an 8-12 GB card, the larger one.

Two things it is not: it is not a layer switch (`VICTORY_*`), and it does not need
this fork changed to take effect.

## Why it is worth knowing about

`VIctory-xmem`'s `crates/victory-loader/src/detail.rs` documents the same lever from
the other side:

> "The title reads them from its own settings (`settings.xml` in its storage,
> `advancedGraphics`: `lodScale`, `smallCullThreshold`, `vehicleLodBias`), and **the
> same values can be set there with no code at all** (with the title closed). These
> switches do it without touching the title's files, for A/B runs and launch scripts:
> the places in `CSettingsManager::ApplySettings` (+0x22434a0, …) that copy each value
> from the live settings into the global the engine reads are made to store the value
> asked for instead."

So `VICTORY_LOD_SCALE` and the rest are conveniences that patch those copies. The
values themselves live in a file, and a player can edit them without any of that.

The measurements we have for the file route are not ours:

| where | hardware | result |
|---|---|---|
| `xmem`'s citations of ToLIManl/VIctory-Hydra | RTX 3060, 1080p at 0.667 scale | world draws 4,069 -> **2,674** a frame at `lodScale` 0.35 / `smallCull` 2.5 / `vehicleLodBias` 0.5, and 2,369 at 0.25 / 3.5 / 1.5 with lower shadows; median **17.4 -> 21.7 fps** |
| `xmem`'s citation of trustno1-coder/VIctory-NVIDIA#446 | RTX 3060 | **5,945 draws / 172 ms -> 4,212 / 125 ms** at one spot (`lodScale` 1.0 -> 0.6, `grassLod` 0.8 -> 0.4, three effects off) |

Those are 3060s at 1080p. A 12 GB laptop at Series S will not match them, and the
point of writing this down is that the number is measurable in one run rather than
argued about.

## The values, and what they do

`<advancedGraphics>` holds about fifty values, all at their maximum in a fresh save.
The ones that move draws and GPU time:

| value | default | range | effect |
|---|---|---|---|
| `lodScale` | `1.0` | 0.05 - 1.0 | how far detailed models reach (xmem measures 1.0 as 1,000 m, 0.1 as 145 m) |
| `smallCullThreshold` | `1.0` | 0.25 - 128 | small objects culled sooner as this rises |
| `vehicleLodBias` | `0.0` | -2 - 4 | distant vehicles simplified sooner |
| `grassLod` | `1.0` | 0 - 1 | grass detail distance |
| `decorationResolutionShift` | `0` | 0 - 2 | decoration texture resolution |
| `maxTexUpgradesPerFrame` | `5` | 0 - 5 | texture upgrades a frame; lower means less streaming churn and more pop-in |
| `ssroSampleCount` | `2` | 1 - 2 | screen-space reflection samples |
| `shadowAlphaTintedShadows`, `shadowParticleShadows`, `shadowLongShadows` | `true`/`true`/`false` | — | the three shadow passes |
| `rtDynamicShadows` | `true` | — | ray-traced dynamic shadows; the single largest thing here after `lodScale` |
| `waterReflectionSSR` | `true` | — | water screen-space reflections |
| `vrsEnabled` | `false` | — | variable-rate shading; a different trade (fewer shading samples in low-contrast areas) rather than fewer draws |

## Before editing: it is not rewritten

A file the game rewrites on exit is not a lever. This one is not rewritten: on the
machine this was written on, `settings.xml`'s last write was **2026-11-27 09:22**,
while the game was run repeatedly up to **11-29**. Editing it with the title closed
therefore holds, and an A/B is `edit -> run -> restore -> run`.

Back the file up the first time anyway.

## How to change one thing at a time

1. Copy `settings.xml` to `settings.xml.before`.
2. Change **one** value per run, and start from the file as shipped, not from the last
   experiment. `lodScale` alone, then `smallCullThreshold` alone.
3. Run the same stretch of the world and compare **draws/frame**, the **GPU column of
   the frame line**, and the median frame - in that order. If draws fall and the GPU
   column does not, the frame was not bound by what was culled and the change is worth
   nothing; if the GPU falls and the frame does not, the wait moved somewhere else
   (preparing or the write-back) and that is a different investigation.
4. `settings.xml.before` back over the file when done.

Expect pop-in in exchange: this is the layer's oldest trade, and the presets in the F1
menu deliberately do not make it for you.

## What this page does not claim

- Not that these values are safe on every card: `rtDynamicShadows` off changes what
  the picture looks like, and `smallCullThreshold` above about 3 starts removing
  objects you could see before.
- Not that the numbers above transfer here. They are cited with their hardware for a
  reason.
