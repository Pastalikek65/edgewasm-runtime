// c-echo — a freestanding C function (no libc) for EdgeWasm-Runtime.
//
// Demonstrates the data-binding contract (WASI preview 1) from plain C:
// the HTTP request body arrives on stdin, and whatever the function writes
// to stdout becomes the HTTP response body. Here the body is read (up to
// 4 KiB) and written back prefixed with "c-echo:".
//
// No wasi-sdk required: the only two WASI imports are declared directly and
// the `_start` export is spelled out, so a stock clang with a wasm target
// builds it (see the Makefile's `build-functions` target):
//
//   clang --target=wasm32 -O2 -nostdlib -Wl,--no-entry src/main.c -o c-echo.wasm
//
// For real-world functions that need libc (malloc, printf, sockets), use
// wasi-sdk instead — see docs/FUNCTION_GUIDE.md.

// WASI preview 1 imports (wasi_snapshot_preview1).
__attribute__((import_module("wasi_snapshot_preview1"), import_name("fd_read")))
int wasi_fd_read(int fd, const void *iovs, int iovs_len, int *nread);

__attribute__((import_module("wasi_snapshot_preview1"), import_name("fd_write")))
int wasi_fd_write(int fd, const void *iovs, int iovs_len, int *nwritten);

// WASI iovec: (buf_ptr: i32, buf_len: i32) — two i32s, natural alignment.
struct iovec {
    const char *buf;
    int len;
};

static char in_buf[4096];
static const char prefix[] = "c-echo:";

__attribute__((export_name("_start")))
void _start(void) {
    // Read the request body from stdin.
    struct iovec read_iov = {in_buf, (int)sizeof(in_buf)};
    int nread = 0;
    wasi_fd_read(0, &read_iov, 1, &nread);
    int n = nread < 0 ? 0 : nread;

    // Write "c-echo:<body>" to stdout; that is the HTTP response body.
    struct iovec write_iov[2] = {
        {prefix, (int)sizeof(prefix) - 1},
        {in_buf, n},
    };
    int nwritten = 0;
    wasi_fd_write(1, write_iov, 2, &nwritten);
}
