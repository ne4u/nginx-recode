# nginx-recode

Response filters for Angie and nginx, in Rust: zstd and brotli in one filter, and
JPEG, PNG and GIF images as WebP. Made for the Angie image of
[corex-plat](https://github.com/ne4u/corex-plat).

**State:** images are converted, animations included. Text is not compressed yet:
that filter passes everything through. Tested on ARM and on Intel/AMD.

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
| `webp_cache size` | `32m` | results, shared by all workers. Survives a reload, not a restart. `0` for none |

The cache goes by the content of an image, not by its URL. It also remembers what
cannot be converted, and for ten minutes what took too long.

`$webp_status` is for logs: `CONVERTED`, `SHARED` (waited for the conversion of
another request), `HIT` (from the cache), `SKIPPED` (cannot be converted, or is no
smaller), `TIMEOUT`, `BUSY` (no room in the queue or the memory). Empty for what
is not an image, or not for WebP.

### What is left alone

The original goes out, unchanged, when WebP could look different or something is
odd: damaged or cut files, CMYK, a gray image with a profile, a PNG in other colors
than sRGB and without a profile, a PNG with an EXIF rotation, frames beyond the
canvas, animations with a canvas of more than 4 million pixels. The same goes for
everything that is not a complete `200` to a `GET` without `Range`, that has a
`Content-Encoding`, or says `Cache-Control: no-transform`.

Color profiles go along. JPEG images are turned upright, all other metadata is
dropped.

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
| `src/webp/mod.rs` | the filter for images: directives, and the way of a request |
| `src/webp/worker.rs` | what is being converted in a worker, and who waits for it |
| `src/webp/pool.rs`, `cache.rs`, `memory.rs`, `accept.rs` | threads, shared cache, held images, `Accept`. They know nothing of nginx |
| `src/webp/zone.rs` | the shared memory of the cache |
| `src/compress.rs` | the filter for text, still empty |
| `image/` | the images themselves, a crate without nginx |
| `image/fuzz/` | feeds it damaged files, with `scripts/fuzz.sh` |
| `src/layout.rs`, `layout.c` | whether Rust and C agree on nginx's structures |
| `src/hooks.rs` | for the tests only, not in the release build |
| `tests/` | run inside coreX's image, with `lab.py` as the harness |

## Rules

**Whatever can panic runs in `chain::guarded`.** A panic must not cross into C, or
Rust ends the worker with all its connections. After one, the response goes on as
if we had not been there. This is why `panic = "unwind"` has to stay in
`Cargo.toml`.

**nginx's structures belong to its one thread.** The threads that convert get an
image and give back a result, and never see a request. A request that waits may end
at any moment: `drop_ctx` then takes it off all lists.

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
(BSD-3-Clause, Copyright 2010, Google Inc.) and Rust crates under MIT, Apache-2.0,
Zlib or similar licenses. `cargo metadata` lists them.
