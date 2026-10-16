/* Test fixture: one of each C shape the symbols resolver must handle, and a
 * main loop for hardware checks. Built for C28x by build.sh; it loads
 * into RAM and runs without the C runtime. fixture_start.asm stands in for
 * the C startup code: it calls fixture_init, then main. */

typedef unsigned int u16; /* int is 16-bit on C28x */
typedef unsigned long u32;
typedef signed int i16;
typedef unsigned long long u64;
typedef float f32;

typedef enum { FIXTURE_OFF, FIXTURE_ON, FIXTURE_FAULT = 7 } fixture_mode;

typedef struct {
    f32 gain;
    f32 offset;
} cal_t;

typedef struct {
    u16 low : 3;
    u16 mid : 5;
    u16 high : 8;
    u16 word;
} bits_t;

typedef union {
    u32 raw;
    f32 value;
} word_u;

typedef struct {
    u16 count;
    u32 total;
    i16 delta;
    u64 stamp;
    cal_t cal[3];
    f32 grid[2][3];
    bits_t bits;
    word_u word;
    fixture_mode mode;
    const u16 *ptr;
} block_t;

volatile block_t g_block;
block_t g_plain;
const u16 g_table[4] = {1, 2, 3, 4};

#pragma DATA_SECTION(g_shared, "shared")
volatile cal_t g_shared;

static u16 s_counter;

/* Self-referential: only reachable through a pointer to its own type. */
typedef struct node {
    struct node *next;
    i16 value;
} node_t;
node_t g_nodes[2];

/* A flexible array member has no length to check indices against. */
typedef struct {
    u16 count;
    u16 data[];
} log_t;
log_t g_log;

/* Signed bitfields sign-extend. */
typedef struct {
    i16 delta : 5;
    u16 rest : 11;
} sbits_t;
sbits_t g_sbits;

/* C11 anonymous members: their fields are the parent's, g_anon.lo. */
typedef struct {
    u16 tag;
    union {
        u32 raw;
        struct {
            u16 lo : 8;
            u16 hi : 8;
            u16 next;
        };
    };
} anon_t;
anon_t g_anon;

/* Tearing probe for hardware checks: main flips it between two values that
 * differ in both 16-bit words. Reading anything else is a torn access. */
#define TOGGLE_A 0x0000FFFFUL
#define TOGGLE_B 0x00010000UL
volatile u32 g_toggle;

u16 fixture_tick(void)
{
    static u16 s_calls;
    s_calls++;
    s_counter += 2U;
    g_block.count++;
    g_plain.ptr = &g_table[s_calls & 3U];
    return s_calls + g_shared.gain;
}

/* Two statics of the same name in different blocks of one function: only
 * TI's linker suffix (s_hits$1, s_hits$2) tells them apart. */
u16 fixture_blocks(u16 select)
{
    if (select) {
        static u16 s_hits;
        return ++s_hits;
    }
    {
        static u16 s_hits;
        return ++s_hits;
    }
}

/* Set before main, as C startup initialises data. After a load, DSLite runs
 * to main, so a debugger sees it already set. */
#define STARTED 0x5A5AU
u16 g_started;

void fixture_init(void)
{
    g_started = STARTED;
}

int main(void)
{
    /* The watchdog is on after reset and would reset the device without
     * the C runtime to service it (F28004x WDCR at 0x7029). */
    asm(" EALLOW");
    *(volatile u16 *)0x7029 = 0x0068;
    asm(" EDIS");
    g_nodes[0].next = &g_nodes[1];
    for (;;) {
        (void)fixture_tick();
        (void)fixture_blocks(g_block.count & 1U);
        g_toggle = g_toggle == TOGGLE_A ? TOGGLE_B : TOGGLE_A;
    }
}
