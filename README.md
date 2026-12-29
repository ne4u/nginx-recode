# nginx-recode

Response filters for Angie and nginx, in Rust: zstd and brotli in one filter, and
JPEG, PNG and GIF images as WebP. Made for the Angie image of
[corex-plat](https://github.com/ne4u/corex-plat).

**State:** images are converted, animations included. Text is compressed, and files
that were compressed before are served. The images were tested on ARM and on
Intel/AMD, zstd and brotli so far on ARM only.

## Compared with the modules it replaces

One module does the work of nginx's `image_filter` (for WebP),
[ngx_brotli](https://github.com/google/ngx_brotli) and
[zstd-nginx-module](https://github.com/tokers/zstd-nginx-module). The files are of
practically the same size, and the server stays responsive under heavy work: one
large image or page no longer holds up everyone else. At light settings, such as
zstd 1 to 3, there is little difference.

| | Old modules | nginx-recode |
| --- | --- | --- |
| **Wait of other requests**, slowest 1% | | |
| while photos of 3.5 MB are converted | 513 ms | 0.7 ms |
| while pages of 1 MB get brotli 6, the default | 23 ms | 0.5 ms |
| while pages of 1 MB get zstd 9 | 14 ms | 0.15 ms |
| **The same photo again**, a JPEG of 3.5 MB | 530 ms, converted each time | 2.7 ms, from the cache |
| **Memory that one connection can take**, 128 requests for 2 MB, nothing read | | |
| brotli 6 | 615 MB | 147 MB |
| brotli 9 | 4,501 MB | 188 MB |
| zstd 19 | worker killed at the test's limit of 6 GB | 173 MB |

- **Processor time:** 13 to 16% less for a conversion to WebP, with files of the same
  size. For pages of 60 and 600 kB 12 to 13% less with brotli 6, and 3 to 32% less with
  zstd 1 to 3, with sizes within 1%.
- **GIF images work**, animations included. `image_filter` answers them with a 415.
- **Damaged images go out unchanged.** `image_filter` converts a JPEG that was cut off.
- **`Accept` is looked at.** `image_filter` sends WebP to every client.
- **Not better:** with zstd 1 and 3, other requests wait about as long as before, and
  zstd 1 takes more memory: 149 MB in the test above, where the old module took 91 MB.
  A page of 5 kB takes about 10% more processor time at some levels, which is 0.003 to
  0.012 ms.

Measured in December 2026 with made-up pages and photos, in Angie 1.12.6 with one
worker, on an ARM Mac. Other machines give other figures. The old modules used
Debian's compression libraries and this one has its own, which may explain a part of
the processor time.

## Images as WebP

```nginx
load_module modules/ngx_http_recode_module.so;

http {
    webp_cache 64m;

    server {
        location / {
            webp on;
            proxy_pass http://backend;
        }
    }
}
```

A JPEG, PNG or GIF goes out as WebP if the client says that it takes that
(`Accept: image/webp`) and the WebP is smaller. The first bytes decide what an
image is, not its `Content-Type`. All images get `Vary: Accept`, also for clients
that get the original.

The conversion runs on threads of its own, and other requests of the worker do
not wait for it. On an AMD EPYC 9V74, it takes 0.25 s for a photo of 2 million
pixels, and 1.5 s for one of 12 million. The request for the image waits, for up to
`webp_timeout`; then it gets the original, and the WebP is there for the next one.
Who asks for an image that is just being converted waits for the same conversion.

| Directive | Default | |
| --- | --- | --- |
| `webp on\|off` | `off` | |
| `webp_quality 0–100` | `80` | |
| `webp_method 0–6` | `4` | more work for smaller files |
| `webp_png_lossless on\|off` | `off` | keep every pixel of a PNG |
| `webp_min_length size` | `1k` | smaller files are left alone |
| `webp_max_length size` | `10m` | larger ones, too |
| `webp_max_pixels number` | `16000000` | a small file can have many |
| `webp_animation_max_pixels number` | `32000000` | all frames together, each as large as the whole; 0 leaves animations alone |
| `webp_timeout time` | `5s` | how long a request waits, and how long a conversion may take. Never more than 9/10 of `send_timeout`, after which nginx would give up the client |

These can be in `http`, `server`, `location` and `if`. The rest is for `http` only:

| Directive | Default | |
| --- | --- | --- |
| `webp_threads number` | `2` | per worker, with a lower priority than the worker |
| `webp_queue number` | `64` | how many more images may wait for a thread, per worker. Beyond that, the original goes out at once |
| `webp_memory size` | `128m` | what a worker may hold in images on their way. What a thread needs to convert comes on top: 17 MB for a photo of 2 million pixels, up to 140 MB for one of 16 million, and up to 250 MB for one with transparency |
| `webp_cache size` | `32m` | results, shared by all workers. Takes memory only as it fills, although Angie's API shows the zone `recode_webp` as full from the start. Survives a reload, not a restart. `0` for none |

The cache goes by the content of an image, not by its URL. It also remembers what
cannot be converted, and for ten minutes what took too long.

`$webp_status` is for logs: `CONVERTED`, `SHARED` (waited for the conversion of
another request), `HIT` (from the cache), `SKIPPED` (cannot be converted, or is no
smaller), `TIMEOUT`, `BUSY` (no room in the queue or the memory). Empty for what
is not an image, or not for WebP. For `$webp_saved` see [What it saves](#what-it-saves).

### What is left alone

The original goes out, unchanged, when WebP could look different or something is
odd: damaged or cut files, CMYK, a gray image with a profile, a PNG in other colors
than sRGB and without a profile, a PNG with an EXIF rotation, frames beyond the
canvas, animations with a canvas of more than 4 million pixels. The same goes for
everything that is not a complete `200` to a `GET` without `Range`, that has a
`Content-Encoding`, or says `Cache-Control: no-transform`, and in locations with
`slice`, where an image comes in parts.

Color profiles go along. JPEG images are turned upright, all other metadata is
dropped.

## zstd and brotli

```nginx
zstd on;
zstd_comp_level 3;
zstd_types text/css application/javascript application/json;
brotli on;
brotli_types text/css application/javascript application/json;
```

The client's weights in `Accept-Encoding` decide, and zstd if it likes both the
same. Who takes neither gets what `gzip` makes of it. As with gzip, this is for
responses `200`, `207`, `403` and `404` without a `Content-Encoding`. `gzip_vary on`
adds `Vary: Accept-Encoding` here, too. `gzip_proxied`, `gzip_disable` and
`gzip_http_version` are for gzip only.

The directives are those of [zstd-nginx-module](https://github.com/tokers/zstd-nginx-module)
and [ngx_brotli](https://github.com/google/ngx_brotli), with the same defaults, so
a configuration for those keeps working. `zstd_window` is new, and there is no
`zstd_dict_file`. **Do not load those modules as well:** the one that is loaded first
gets the directives, and the others do nothing.

| Directive | Default | |
| --- | --- | --- |
| `zstd on\|off`, `brotli on\|off` | `off` | |
| `zstd_comp_level number` | `1` | up to 22; negative ones are faster and larger |
| `brotli_comp_level 0–11` | `6` | |
| `zstd_window size` | `1m` | 1k to 8m. More than 1m hardly helps, and takes memory |
| `brotli_window size` | `512k` | 1k to 16m. At levels 0 and 1, 64k at most |
| `zstd_types`, `brotli_types` | `text/html` | which is always one of them. `*` for all |
| `zstd_min_length`, `brotli_min_length` | `20` | by `Content-Length`, if there is one |
| `zstd_buffers`, `brotli_buffers` | `8 16k` | number and size, for what the client has not taken yet |
| `zstd_static`, `brotli_static` | `off` | see below |
| `compress_threads number` | `2` | per worker, in `http` only. `0`: no threads |
| `compress_memory size` | `128m` | what a worker may take for responses in progress, in `http` only. See below |

What takes longer than half a millisecond runs on threads, so other requests of the
worker do not wait for it. If those have more than 0.1 s of work each waiting, new
responses are compressed at zstd level 3 or brotli level 4 at most, until that is
done. So a high level cannot stop a server; it only gets less use under load.

A long response takes about 2 MB of memory while it is in progress with zstd 1, 9 MB
with brotli 6, 19 MB with zstd 19, and 40 MB with brotli 9. Small ones take far less.
A client that reads slowly keeps that for as long as it likes, and can ask for a
hundred responses in one connection. So when `compress_memory` is used up, new
responses are compressed at zstd level 1 or brotli level 0 with a window of 64k, which
takes about as much memory as gzip, until others have ended. On top of that, each thread
keeps up to 5 MB from its last zstd response for the next one of about that size.

`$compress_ratio`, `$compress_in` and `$compress_out` are for logs: `4.31`, and the
bytes before and after. Empty for what this module did not compress.

### Compressed before

With `zstd_static on` or `brotli_static on`, a request for the file `page.html` gets
`page.html.zst` or `page.html.br`, if there is one and the client takes it. With
`always`, it gets that whatever the client says. This works like nginx's
`gzip_static`, with `Range`, `ETag` and `open_file_cache`. Keeping both files up to
date is up to whoever makes them.

## What it saves

`$compress_saved` and `$webp_saved` are the bytes that a response got smaller by, and
`$gzip_saved` is the same for nginx's own gzip. They are empty for what was not made
smaller here, such as files that were compressed before, and never below 0. Angie can
add them up, by any name:

```nginx
metric_zone  saved:1m  gauge;                       # in http
metric  saved  shop.zstd_brotli=$compress_saved;    # in a location
metric  saved  shop.gzip=$gzip_saved;
metric  saved  shop.webp=$webp_saved;
```

`/status/http/metric_zones/saved/metrics` of its API then has the sums. They survive a
reload, but not a restart. A location with a `metric` of its own does not inherit those
from above.

## Build and test

Needs Docker, and checkouts of `corex-plat` and `nginx-xngin` next to this one
(or `COREX_PLAT` and `NGINX_XNGIN` with their paths).

```sh
scripts/build.sh        # -> build/ngx_http_recode_module.so
scripts/test.sh         # all checks, and the tests in coreX's Angie image
scripts/fuzz.sh 60      # damaged images for a minute; run it after a change in image/
```

The first run also compiles AWS-LC and Angie, from the stage `angie-build` of
corex-plat's `angie/Dockerfile`, and keeps the result as the image
`corex-angie-build:local`. **Remove that image after a change to that
Dockerfile.** `test_built_for_this_very_angie` fails if it was forgotten and the
configure arguments differ from those of the image that coreX runs.

Angie only loads a module that was built for its exact version.

## Layout

| | |
| --- | --- |
| `src/lib.rs` | what `load_module` reads, with the order of the filters |
| `src/chain.rs` | our place in nginx's filter chain |
| `src/guard.rs` | keeps a panic from ending the worker |
| `src/conf.rs`, `variables.rs`, `headers.rs` | shorter ways to write directives and variables, and to read headers |
| `src/pool.rs` | the threads. Knows nothing of nginx |
| `src/wake.rs` | how a thread tells nginx that it is done, and how a request goes on |
| `src/accept.rs` | what a client takes. Knows nothing of nginx |
| `src/webp/mod.rs` | the filter for images: directives, and the way of a request |
| `src/webp/worker.rs` | what is being converted in a worker, and who waits for it |
| `src/webp/convert.rs`, `cache.rs`, `memory.rs` | what a thread does, shared cache, held images. They know nothing of nginx |
| `src/webp/zone.rs` | the shared memory of the cache |
| `src/compress/mod.rs` | the filter for text: directives, and the way of a response |
| `src/compress/worker.rs` | which responses have a piece at a thread |
| `src/compress/encoder.rs` | zstd and brotli, and what they cost. Knows nothing of nginx |
| `src/compress/files.rs` | files that were compressed before |
| `image/` | the images themselves, a crate without nginx |
| `image/fuzz/` | feeds it damaged files, with `scripts/fuzz.sh` |
| `src/layout.rs`, `layout.c` | whether Rust and C agree on nginx's structures |
| `src/hooks.rs` | for the tests only, not in the release build |
| `tests/` | run inside coreX's image, with `lab.py` as the harness |

## Rules

**Whatever can panic runs in `chain::guarded`.** A panic must not cross into C, or
Rust ends the worker with all its connections. After one, the response goes on as
if we had not been there. Only a response that is partly compressed already cannot:
it breaks off, so that nobody takes it for complete. This is why `panic = "unwind"`
has to stay in `Cargo.toml`.

**nginx's structures belong to its one thread.** The threads get an image or a copy
of some text and give back a result, and never see a request. A request that waits
may end at any moment: `drop_ctx` or `drop_response` then takes it off all lists, by its address and not
by what it says about itself. A result for one that is gone would end up in the
memory of another response.

**No borrow of the worker's state while a request is woken.** Waking one can end
others, and those change the same state.

**The order in `ngx_module_order` matters.** nginx runs the filters from the last
module to the first:

```text
copy → xngin → headers → sub → … → recode webp → … → recode compress → gzip
```

So agents behind xngin see the body as the server sent it, and nothing is
compressed before it has been converted.

## License

Apache-2.0 with the [Commons Clause](https://commonsclause.com/) restriction: free to
use, modify, and self-host; selling the software or a hosted or managed service built
on it requires a commercial license. See `LICENSE`.

A built module contains [libwebp](https://chromium.googlesource.com/webm/libwebp)
(BSD-3-Clause, Copyright 2010, Google Inc.),
[mzstd](https://github.com/M-Compressors/mzstd) (MIT or Apache-2.0), a port of
[zstd](https://github.com/facebook/zstd) (BSD-3-Clause, Copyright Meta Platforms,
Inc. and affiliates) to Rust, [mbrotli](https://github.com/M-Compressors/mbrotli) (MIT or
Apache-2.0), a port of [brotli](https://github.com/google/brotli) (MIT, Copyright 2009,
2010, 2013-2016 by the Brotli Authors) to Rust, and Rust crates under MIT, Apache-2.0, Zlib or
similar licenses. `cargo metadata` lists them.
