/* Test fixture for the symbols package: one of each C shape the resolver
 * must handle. Built for C28x by build.sh; only the DWARF matters, the
 * program never needs to run. */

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

u16 fixture_tick(void)
{
    static u16 s_calls;
    s_calls++;
    s_counter += 2U;
    g_block.count++;
    g_plain.ptr = &g_table[s_calls & 3U];
    return s_calls + g_shared.gain;
}

int main(void)
{
    for (;;) {
        (void)fixture_tick();
    }
}
