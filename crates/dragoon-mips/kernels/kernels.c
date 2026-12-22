// Integer work of the kinds games do, for the benchmark. Built for the R4300 with Clang. Each kernel gives a checksum.

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef int i32;
typedef long long i64;

#define CALL __attribute__((noinline))
#define ENTRY __attribute__((section(".entry"), used))

static u32 state;
static u32 rnd(void) {
    state ^= state << 13;
    state ^= state >> 17;
    return state ^= state << 5;
}

void *memcpy(void *to, const void *from, u32 n) {
    u8 *t = to;
    const u8 *f = from;
    for (; n >= 4 && !(((u32)t | (u32)f) & 3); n -= 4, t += 4, f += 4) *(u32 *)t = *(const u32 *)f;
    while (n--) *t++ = *f++;
    return to;
}
void *memset(void *to, int x, u32 n) {
    u8 *t = to;
    while (n--) *t++ = x;
    return to;
}

static u8 bytes[1 << 16], packed[1 << 17], out[1 << 16];
static u32 table[256];

// Table-driven checksum: one tight loop.
static u32 crc(void) {
    state = 1;
    for (u32 i = 0; i < 256; i++) {
        u32 c = i;
        for (int k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ c >> 1 : c >> 1;
        table[i] = c;
    }
    for (u32 i = 0; i < sizeof bytes; i++) bytes[i] = i * 7 ^ i >> 5;
    u32 c = ~0u;
    for (int k = 0; k < 6; k++)
        for (u32 i = 0; i < sizeof bytes; i++) c = table[(c ^ bytes[i]) & 255] ^ c >> 8;
    return ~c;
}

// Copies of many sizes, as every engine does.
static u32 copy(void) {
    state = 2;
    u32 sum = 0;
    for (int k = 0; k < 6000; k++) {
        u32 r = rnd();
        memcpy(out + (r & 0x7ff0), bytes + (r >> 16 & 0x7ff0), r >> 12 & 511);
        sum += out[r & 0x7fff];
    }
    return sum;
}

// LZ with flag words, like the compressed assets of many N64 games.
static u32 pack(u32 n) {
    static u16 last[4096];
    memset(last, 0, sizeof last);
    u32 o = 0, flags_at = 0, bit = 0;
    for (u32 i = 0; i < n;) {
        if (!bit) flags_at = o, packed[o++] = 0, bit = 128;
        u32 h = (bytes[i] * 33 ^ bytes[i + 1] * 5 ^ bytes[i + 2]) & 4095, m = last[h], len = 0;
        last[h] = i;
        if (m && i - m < 4096)
            while (len < 18 && i + len < n && bytes[m + len] == bytes[i + len]) len++;
        if (len >= 3) {
            u32 d = i - m - 1;
            packed[o++] = (len - 3) << 4 | d >> 8, packed[o++] = d;
            i += len;
        } else {
            packed[flags_at] |= bit;
            packed[o++] = bytes[i++];
        }
        bit >>= 1;
    }
    return o;
}
static u32 unpack(u32 n) {
    const u8 *p = packed;
    u8 *o = out, *end = out + n;
    u32 flags = 0, left = 0;
    while (o < end) {
        if (!left) flags = *p++, left = 8;
        if (flags & 128) {
            *o++ = *p++;
        } else {
            u32 a = *p++, d = (a & 15) << 8 | *p++, len = (a >> 4) + 3;
            for (const u8 *from = o - d - 1; len--;) *o++ = *from++;
        }
        flags <<= 1, left--;
    }
    return o - out;
}
static u32 lz(void) {
    state = 3;
    for (u32 i = 0; i < sizeof bytes; i++) bytes[i] = rnd() & 7 ? bytes[(i * 5 & 1023)] : rnd();
    u32 n = pack(40000), sum = 0;
    for (int k = 0; k < 3; k++) sum += unpack(40000);
    for (u32 i = 0; i < 40000; i++) sum += out[i] != bytes[i];
    return sum + n;
}

// Recursion and many small calls.
static u32 keys[8192];
CALL static int before(u32 a, u32 b) { return (a ^ 0x5555) < (b ^ 0x5555); }
CALL static void quick(u32 *a, i32 n) {
    while (n > 12) {
        u32 p = a[n / 2];
        i32 i = -1, j = n;
        for (;;) {
            do i++; while (before(a[i], p));
            do j--; while (before(p, a[j]));
            if (i >= j) break;
            u32 t = a[i];
            a[i] = a[j], a[j] = t;
        }
        quick(a, j + 1);
        a += j + 1, n -= j + 1;
    }
    for (i32 i = 1; i < n; i++) {
        u32 x = a[i];
        i32 j = i;
        for (; j > 0 && before(x, a[j - 1]); j--) a[j] = a[j - 1];
        a[j] = x;
    }
}
static u32 sort(void) {
    state = 4;
    for (int i = 0; i < 8192; i++) keys[i] = rnd();
    quick(keys, 8192);
    u32 sum = 0;
    for (int i = 1; i < 8192; i++) sum = sum * 31 + ((keys[i] - keys[i - 1]) >> 3);
    return sum;
}

// Fixed-point matrices: long straight blocks that need many registers.
typedef struct { i32 m[4][4]; } Mtx;
CALL static void mul(Mtx *r, const Mtx *a, const Mtx *b) {
    for (int i = 0; i < 4; i++)
        for (int j = 0; j < 4; j++) {
            i64 s = 0;
            for (int k = 0; k < 4; k++) s += (i64)a->m[i][k] * b->m[k][j];
            r->m[i][j] = s >> 16;
        }
}
static u32 matrix(void) {
    static Mtx a[16], r;
    state = 5;
    for (int i = 0; i < 256; i++) a[i / 16].m[i / 4 % 4][i % 4] = (i32)rnd() >> 14;
    u32 sum = 0;
    for (int k = 0; k < 3000; k++) {
        mul(&r, &a[k & 15], &a[k * 7 >> 2 & 15]);
        a[k & 15].m[k >> 4 & 3][k & 3] += r.m[1][2] & 255;
        sum += r.m[k & 3][k >> 2 & 3];
    }
    return sum;
}

// Objects in a list, each with a state and a function to call: branches, short blocks, calls through pointers.
typedef struct Object {
    struct Object *next;
    void (*think)(struct Object *);
    i32 x, y, dx, dy, timer;
    u16 flags;
    u8 kind, health;
} Object;
static Object objects[400];
CALL static void walk(Object *o) {
    o->x += o->dx, o->y += o->dy;
    if (o->x < 0 || o->x > 0x40000) o->dx = -o->dx, o->flags ^= 1;
    if (o->y < 0) o->y = 0, o->dy = 0, o->flags |= 2;
    else o->dy -= 40;
}
CALL static void wait(Object *o) {
    if (--o->timer <= 0) o->timer = 30 + (rnd() & 31), o->think = walk, o->dy = 900;
}
CALL static void hurt(Object *o) {
    if (o->flags & 2 && o->health) o->health--;
    if (!o->health) o->health = 90, o->flags &= ~2, o->think = wait;
    else if (o->timer++ > 60) o->timer = 0, o->think = walk;
}
static u32 list(void) {
    state = 6;
    for (int i = 0; i < 400; i++) {
        Object *o = &objects[i * 37 % 400];
        *o = (Object){&objects[(i + 1) * 37 % 400], i % 3 ? walk : hurt, rnd() & 0x3ffff, rnd() & 0xffff, (i32)rnd() >> 22, 0, i & 31, 0, i & 3, 50};
    }
    objects[399 * 37 % 400].next = 0;
    u32 sum = 0;
    for (int k = 0; k < 120; k++) {
        for (Object *o = &objects[0]; o; o = o->next) {
            o->think(o);
            switch (o->kind) {
            case 0: sum += o->x >> 8; break;
            case 1: if (o->flags & 1) sum ^= o->y; break;
            case 2: sum -= o->health; break;
            default: if (o->flags & 2 && !(k & 15)) o->think = hurt;
            }
        }
    }
    return sum;
}

// A graphics command list: packing fields into words and writing them.
static u32 commands[1 << 14];
CALL static u32 *rect(u32 *p, i32 x, i32 y, i32 w, i32 h, u32 tile) {
    if (x < 0) w += x, x = 0;
    if (y < 0) h += y, y = 0;
    if (w <= 0 || h <= 0) return p;
    *p++ = 0xe4000000 | (x + w & 0xfff) << 12 | (y + h & 0xfff);
    *p++ = tile << 24 | (x & 0xfff) << 12 | (y & 0xfff);
    *p++ = 0xe1000000, *p++ = (tile * 32) << 16 | (y & 31) << 5;
    *p++ = 0xf1000000, *p++ = 1 << 26 | 1 << 10;
    return p;
}
static u32 display(void) {
    state = 7;
    u32 sum = 0;
    for (int k = 0; k < 24; k++) {
        u32 *p = commands;
        for (int i = 0; i < 1200; i++) {
            i32 x = (i * 13 + k) % 340 - 16, y = (i * 7 + k * 3) % 260 - 16;
            p = rect(p, x, y, 16 + (i & 15), 16, i & 7);
        }
        *p++ = 0xb8000000, *p++ = 0;
        for (u32 *q = commands; q < p; q += 2) sum = (sum << 1 | sum >> 31) + (q[0] ^ q[1]);
    }
    return sum;
}

// A script interpreter: one switch through a jump table.
static u32 script(void) {
    static const u8 code[] = {
        0, 0, 200, 0, 1, 0, 1, 2, 7,             // r0 = 200, r1 = 0, r2 = 7
        2, 1, 2, 3, 2, 1, 4, 2, 0, 5, 1, 2, 6, 3, 2, 7, 3, 2, // r1 += r2; r2 ^= r1; r2 += r0; swap; r3 = r2 >> 3; r2 += r3
        8, 0, 9, 10,                             // if (--r0) goto 9; end
    };
    u32 r[4] = {0}, sum = 0;
    for (int k = 0; k < 120; k++) {
        const u8 *p = code;
        for (int run = 1; run;) {
            switch (*p++) {
            case 0: r[p[0]] = p[1], p += 2; break;
            case 1: r[p[0]] = p[1] + k, p += 2; break;
            case 2: r[p[0]] += r[p[1]], p += 2; break;
            case 3: r[p[0]] ^= r[p[1]], p += 2; break;
            case 4: r[p[0]] += r[p[1]] * 3, p += 2; break;
            case 5: { u32 t = r[p[0]]; r[p[0]] = r[p[1]], r[p[1]] = t, p += 2; break; }
            case 6: r[p[0]] = r[p[1]] >> 3, p += 2; break;
            case 7: r[p[1]] += r[p[0]], p += 2; break;
            case 8: if (--r[p[0]]) p = code + p[1]; else p += 2; break;
            default: run = 0;
            }
        }
        sum = sum * 17 + r[1];
    }
    return sum;
}

ENTRY u32 (*const kernels[])(void) = {crc, copy, lz, sort, matrix, list, display, script, 0};
