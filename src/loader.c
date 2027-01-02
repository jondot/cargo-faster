// Preloaded into a test binary. Maps the patch image and redirects each old
// function to its new version before main() runs. In any other process it does
// nothing.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

struct header {
    char magic[8];
    uint64_t base, mem_size, file_off, file_size;
    uint64_t ro_off, rw_off; // [0,ro) r-x, [ro,rw) r--, [rw,end) rw-
    uint64_t eh_frame;       // address, 0 if none
    uint64_t n_redirects, redirects_off;
    uint64_t n_imports, imports_off;
    uint64_t exe_dev, exe_ino, exe_mtime_ns;
};
struct redirect { uint64_t from, to; };
struct import { uint64_t slot, name_off; };

// Set in a program that a test started. Another process cannot see why it
// failed, so it leaves the same note as a program without a patch.
static const char *note_of_program;

static void die(const char *what) {
    if (note_of_program) {
        int fd = open(note_of_program, O_WRONLY | O_CREAT | O_CLOEXEC, 0644);
        if (fd >= 0) close(fd);
    }
    fprintf(stderr, "cargo-faster loader: %s; refusing to run unpatched code\n", what);
    _exit(97);
}

// The image of this program, if the tests have a list of those they start.
// Returns 0 if it is not in the list; an empty path means that no edit is in it.
static int find_program(const char *list, char *image, size_t size) {
    struct stat exe;
    FILE *f = fopen(list, "re");
    if (!f) return 0;
    int found = 0;
    char line[4200];
    if (!stat("/proc/self/exe", &exe))
        while (!found && fgets(line, sizeof line, f)) {
            unsigned long long dev, ino;
            int at = 0;
            if (sscanf(line, "%llu %llu%n", &dev, &ino, &at) < 2 || dev != exe.st_dev || ino != exe.st_ino) continue;
            line[strcspn(line, "\n")] = 0;
            at += line[at] == ' ';
            snprintf(image, size, "%s", line + at);
            found = 1;
        }
    fclose(f);
    return found;
}

// The tests started another program of the workspace. It may contain the old
// version of an edited function: leave a note and stop. Without a note to
// leave (`cargo faster run`) only say so.
static void guard(const char **image) {
    static char found[4200];
    const char *own = getenv("FASTER_OWN"), *self = getenv("FASTER_SELF"), *note = getenv("FASTER_STARTED");
    if (!own || !self) return;
    char exe[4096];
    ssize_t n = readlink("/proc/self/exe", exe, sizeof exe - 1);
    if (n <= 0) return;
    exe[n] = 0;
    if (strncmp(exe, own, strlen(own)) || !strcmp(exe, self)) return;
    const char *list = getenv("FASTER_PROGRAMS");
    if (list && find_program(list, found, sizeof found)) {
        *image = *found ? found : 0;
        note_of_program = note;
        return;
    }
    if (!note) {
        fprintf(stderr, "faster: note: %s may contain old versions of edited code\n", exe);
        return;
    }
    int fd = open(note, O_WRONLY | O_CREAT | O_CLOEXEC, 0644);
    if (fd < 0) die("cannot write a note");
    close(fd);
    die("the tests start a program of this workspace");
}

__attribute__((constructor)) static void hot_load(void) {
    // Try the patch, but do not start the program.
    int check = getenv("FASTER_CHECK") != 0;
    const char *path = getenv("FASTER_IMAGE");
    if (!check) guard(&path);
    if (!path) return;
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) die("cannot open patch image");
    struct stat st, exe;
    if (fstat(fd, &st) || stat("/proc/self/exe", &exe)) die("stat failed");
    char *f = mmap(0, st.st_size, PROT_READ, MAP_PRIVATE, fd, 0);
    close(fd);
    if (f == MAP_FAILED) die("cannot map patch file");
    struct header *h = (struct header *)f;
    if (memcmp(h->magic, "HOTIMG1", 8)) die("bad patch image");
    uint64_t mt = (uint64_t)exe.st_mtim.tv_sec * 1000000000ull + exe.st_mtim.tv_nsec;
    if (exe.st_dev != h->exe_dev || exe.st_ino != h->exe_ino) {
        if (check) die("the patch is for another program");
        munmap(f, st.st_size);
        return;
    }
    if (mt != h->exe_mtime_ns) die("test binary changed since the patch was made");

    void *want = (void *)h->base;
    char *m = mmap(want, h->mem_size, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    if (m != want) die("patch address range is taken");
    memcpy(m, f + h->file_off, h->file_size);

    struct import *im = (struct import *)(f + h->imports_off);
    for (uint64_t i = 0; i < h->n_imports; i++) {
        void *p = dlsym(RTLD_DEFAULT, f + im[i].name_off);
        if (!p) die("unresolved import");
        *(void **)im[i].slot = p;
    }
    if (h->ro_off && mprotect(m, h->ro_off, PROT_READ | PROT_EXEC)) die("mprotect");
    if (h->rw_off > h->ro_off && mprotect(m + h->ro_off, h->rw_off - h->ro_off, PROT_READ)) die("mprotect");

    if (h->eh_frame) {
        void (*reg)(void *) = (void (*)(void *))dlsym(RTLD_DEFAULT, "__register_frame");
        if (!reg) die("no __register_frame");
        reg((void *)h->eh_frame);
    }
    struct redirect *r = (struct redirect *)(f + h->redirects_off);
    long pg = sysconf(_SC_PAGESIZE);
    for (uint64_t i = 0; i < h->n_redirects; i++) {
        uint64_t a = r[i].from & ~(uint64_t)(pg - 1);
        uint64_t e = (r[i].from + 5 + pg - 1) & ~(uint64_t)(pg - 1);
        if (mprotect((void *)a, e - a, PROT_READ | PROT_WRITE | PROT_EXEC)) die("mprotect text");
        unsigned char *p = (unsigned char *)r[i].from;
        int32_t rel = (int32_t)((int64_t)r[i].to - (int64_t)(r[i].from + 5));
        p[0] = 0xE9;
        memcpy(p + 1, &rel, 4);
        mprotect((void *)a, e - a, PROT_READ | PROT_EXEC);
    }
    munmap(f, st.st_size);
    if (check) _exit(0);
}
