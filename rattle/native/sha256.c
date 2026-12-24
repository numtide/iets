/* SHA-256 over whole blocks, with the SHA instructions if the processor has them. The caller pads (FIPS 180-4, 5.1.1). */
#ifdef __aarch64__
#include <arm_neon.h>
#include <sys/auxv.h>
#else
#include <cpuid.h>
#include <immintrin.h>
#endif
#include <stdint.h>
#include <stddef.h>
#include <string.h>

static const uint32_t K[64] __attribute__((aligned(16))) = {
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
};

/* `lanes` separate messages in step: one message can't fill the SHA unit, since each round waits for the last. */
#ifdef __aarch64__
#define NI __attribute__((target("+sha2")))
NI static inline __attribute__((always_inline))
void with_sha(uint32_t (*state)[8], const uint8_t *const *data, size_t blocks, const int lanes) {
  uint32x4_t abcd[2], efgh[2], w[2][4];
  for (int l = 0; l < lanes; l++) abcd[l] = vld1q_u32(state[l]), efgh[l] = vld1q_u32(state[l] + 4);
  for (size_t at = 0; at < blocks * 64; at += 64) {
    uint32x4_t abcd0[2], efgh0[2];
    for (int l = 0; l < lanes; l++) abcd0[l] = abcd[l], efgh0[l] = efgh[l];
#pragma GCC unroll 16
    for (int i = 0; i < 16; i++) {
#pragma GCC unroll 2
      for (int l = 0; l < lanes; l++) {
        uint32x4_t *now = &w[l][i % 4], next = w[l][(i + 1) % 4];
        if (i < 4) {
          *now = vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(data[l] + at + 16 * i)));
        } else {
          *now = vsha256su1q_u32(vsha256su0q_u32(*now, next), w[l][(i + 2) % 4], w[l][(i + 3) % 4]);
        }
        uint32x4_t k = vaddq_u32(*now, vld1q_u32(K + 4 * i)), old = abcd[l];
        abcd[l] = vsha256hq_u32(old, efgh[l], k);
        efgh[l] = vsha256h2q_u32(efgh[l], old, k);
      }
    }
    for (int l = 0; l < lanes; l++) abcd[l] = vaddq_u32(abcd[l], abcd0[l]), efgh[l] = vaddq_u32(efgh[l], efgh0[l]);
  }
  for (int l = 0; l < lanes; l++) vst1q_u32(state[l], abcd[l]), vst1q_u32(state[l] + 4, efgh[l]);
}
static int finds_sha(void) { return (getauxval(AT_HWCAP) & HWCAP_SHA2) != 0; }
#else
#define NI __attribute__((target("sha,sse4.1")))
NI static inline __attribute__((always_inline))
void with_sha(uint32_t (*state)[8], const uint8_t *const *data, size_t blocks, const int lanes) {
  const __m128i swap = _mm_set_epi64x(0x0c0d0e0f08090a0b, 0x0405060700010203);
  __m128i abef[2], cdgh[2], w[2][4];
  for (int l = 0; l < lanes; l++) {
    __m128i cdab = _mm_shuffle_epi32(_mm_loadu_si128((const __m128i *)state[l]), 0xb1);
    __m128i efgh = _mm_shuffle_epi32(_mm_loadu_si128((const __m128i *)state[l] + 1), 0x1b);
    abef[l] = _mm_alignr_epi8(cdab, efgh, 8);
    cdgh[l] = _mm_blend_epi16(efgh, cdab, 0xf0);
  }
  for (size_t at = 0; at < blocks * 64; at += 64) {
    __m128i abef0[2], cdgh0[2];
    for (int l = 0; l < lanes; l++) abef0[l] = abef[l], cdgh0[l] = cdgh[l];
#pragma GCC unroll 16
    for (int i = 0; i < 16; i++) {
#pragma GCC unroll 2
      for (int l = 0; l < lanes; l++) {
        __m128i *now = &w[l][i % 4], last = w[l][(i + 3) % 4];
        if (i < 4) {
          *now = _mm_shuffle_epi8(_mm_loadu_si128((const __m128i *)(data[l] + at) + i), swap);
        } else {
          __m128i sum = _mm_add_epi32(_mm_sha256msg1_epu32(*now, w[l][(i + 1) % 4]), _mm_alignr_epi8(last, w[l][(i + 2) % 4], 4));
          *now = _mm_sha256msg2_epu32(sum, last);
        }
        __m128i k = _mm_add_epi32(*now, _mm_load_si128((const __m128i *)K + i));
        cdgh[l] = _mm_sha256rnds2_epu32(cdgh[l], abef[l], k);
        abef[l] = _mm_sha256rnds2_epu32(abef[l], cdgh[l], _mm_shuffle_epi32(k, 0x0e));
      }
    }
    for (int l = 0; l < lanes; l++) abef[l] = _mm_add_epi32(abef[l], abef0[l]), cdgh[l] = _mm_add_epi32(cdgh[l], cdgh0[l]);
  }
  for (int l = 0; l < lanes; l++) {
    __m128i feba = _mm_shuffle_epi32(abef[l], 0x1b), dchg = _mm_shuffle_epi32(cdgh[l], 0xb1);
    _mm_storeu_si128((__m128i *)state[l], _mm_blend_epi16(feba, dchg, 0xf0));
    _mm_storeu_si128((__m128i *)state[l] + 1, _mm_alignr_epi8(dchg, feba, 8));
  }
}
static int finds_sha(void) {
  unsigned a, b = 0, c, d;
  return __get_cpuid_count(7, 0, &a, &b, &c, &d) && b & bit_SHA;
}
#endif

NI static void one(uint32_t (*state)[8], const uint8_t *const *data, size_t blocks) { with_sha(state, data, blocks, 1); }
NI static void two(uint32_t (*state)[8], const uint8_t *const *data, size_t blocks) { with_sha(state, data, blocks, 2); }

static inline uint32_t turn(uint32_t x, int by) { return x >> by | x << (32 - by); }

static void portable(uint32_t s[8], const uint8_t *data, size_t blocks) {
  for (; blocks; blocks--, data += 64) {
    uint32_t w[16], v[8];
    memcpy(v, s, sizeof v);
    for (int from = 0; from < 64; from += 16) {
#pragma GCC unroll 16
      for (int i = 0; i < 16; i++) {
/* The working variables a to h, which move by one place in each round. */
#define V(n) v[(n - i) & 7]
        if (!from) {
          memcpy(&w[i], data + 4 * i, 4);
          w[i] = __builtin_bswap32(w[i]);
        } else {
          uint32_t p = w[(i + 1) % 16], q = w[(i + 14) % 16];
          w[i] += (turn(p, 7) ^ turn(p, 18) ^ p >> 3) + w[(i + 9) % 16] + (turn(q, 17) ^ turn(q, 19) ^ q >> 10);
        }
        uint32_t a = V(0), b = V(1), c = V(2), e = V(4), f = V(5), g = V(6);
        uint32_t t = V(7) + (turn(e, 6) ^ turn(e, 11) ^ turn(e, 25)) + ((e & f) ^ (~e & g)) + K[from + i] + w[i];
        V(3) += t;
        V(7) = t + (turn(a, 2) ^ turn(a, 13) ^ turn(a, 22)) + ((a & b) | (c & (a | b)));
#undef V
      }
    }
    for (int i = 0; i < 8; i++) s[i] += v[i];
  }
}

static int has_sha; /* 0: not known yet, 1: no, 2: yes */

/* Tells whether the SHA instructions are in use. With `never`, they aren't from now on: for tests. */
int native_sha256_fast(int never) {
  int known = __atomic_load_n(&has_sha, __ATOMIC_RELAXED);
  if (!known || never) {
    known = !never && finds_sha() ? 2 : 1;
    __atomic_store_n(&has_sha, known, __ATOMIC_RELAXED);
  }
  return known == 2;
}

/* Adds `blocks` blocks of 64 bytes from each of `lanes` messages, 1 or 2, to its state. */
void native_sha256(uint32_t (*state)[8], const uint8_t *const *data, size_t blocks, int lanes) {
  if (native_sha256_fast(0)) {
    (lanes == 2 ? two : one)(state, data, blocks);
  } else {
    for (int l = 0; l < lanes; l++) portable(state[l], data[l], blocks);
  }
}
