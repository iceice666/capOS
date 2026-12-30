// Freestanding Linux arm64 guest. No Linux sysroot or external image needed.
static long syscall5(long nr, long a, long b, long c, long d, long e) {
    register long x8 asm("x8") = nr;
    register long x0 asm("x0") = a;
    register long x1 asm("x1") = b;
    register long x2 asm("x2") = c;
    register long x3 asm("x3") = d;
    register long x4 asm("x4") = e;
    asm volatile("svc 0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4) : "memory");
    return x0;
}

#define mount(src, dest, type, options) syscall5(40, (long)src, (long)dest, (long)type, 0, (long)options)
#define open(path, flags) syscall5(56, -100, (long)path, flags, 0600, 0)
#define write(fd, s) syscall5(64, fd, (long)s, sizeof(s)-1, 0, 0)
#define check(test) do { if (!(test)) { write(2, "failed: " #test "\n"); return 1; } } while (0)

// Linux sockaddr_vm, AF_VSOCK = 40, VMADDR_CID_HOST = 2.
static long connect_host(unsigned port) {
    struct {
        unsigned short family, reserved;
        unsigned port, cid, padding;
    } addr = {40, 0, port, 2, 0};
    long fd = syscall5(198, 40, 1, 0, 0, 0);
    if (fd < 0) return fd;
    long rc = syscall5(203, fd, (long)&addr, sizeof(addr), 0, 0);
    return rc < 0 ? rc : fd;
}

static int probe(void) {
    write(1, "Linux arm64 started\n");
    check(open("/new", 65) < 0);
    check(mount("capos-ctl", "/ctl", "virtiofs", 0) == 0);
    check(mount("ws0", "/work", "virtiofs", 0) == 0);
    long fd = open("/work/file", 0);
    char byte;
    check(fd >= 0 && syscall5(63, fd, (long)&byte, 1, 0, 0) == 1 && byte == 'A');
    check(open("/work/file", 1) < 0);
    check(open("/work/new", 65) < 0);
    write(1, "read-only share OK\n");
    check(mount("tmpfs", "/tmp", "tmpfs", 0) == 0);
    check(syscall5(34, -100, (long)"/tmp/upper", 0700, 0, 0) == 0);
    check(syscall5(34, -100, (long)"/tmp/scratch", 0700, 0, 0) == 0);
    check(mount("overlay", "/merged", "overlay",
                "lowerdir=/work,upperdir=/tmp/upper,workdir=/tmp/scratch,redirect_dir=off,metacopy=off,index=off") == 0);
    fd = open("/merged/file", 1);
    check(fd >= 0 && write(fd, "B") == 1);
    fd = open("/tmp/upper/file", 0);
    check(fd >= 0 && syscall5(63, fd, (long)&byte, 1, 0, 0) == 1 && byte == 'B');
    if (open("/ctl/vsock", 0) >= 0) {
        fd = connect_host(1024);
        check(fd >= 0);
        check(write(fd, "V") == 1);
        check(syscall5(63, fd, (long)&byte, 1, 0, 0) == 1 && byte == 'K');
    } else {
        check(connect_host(1024) < 0);
    }
    check(connect_host(1025) < 0);
    fd = open("/ctl/result", 65);
    check(fd >= 0 && write(fd, "OK") == 2);
    return 0;
}

void _start(void) {
    syscall5(93, probe(), 0, 0, 0, 0);
}
