// In-VM Android benchmark and translator compatibility suite for QemuPlay (arm64-v8a & x86_64).
// Builds both as a JNI shared library (libtetobench.so) loaded via libqp_bridge.so
// and as a standalone native CLI binary (-DTETO_BENCH_STANDALONE_MAIN).

#include <algorithm>
#include <array>
#include <atomic>
#include <cerrno>
#include <cfenv>
#include <cmath>
#include <csignal>
#include <cstdarg>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <fstream>
#include <iomanip>
#include <memory>
#include <numeric>
#include <pthread.h>
#include <setjmp.h>
#include <sstream>
#include <string>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <thread>
#include <unistd.h>
#include <vector>

#include <linux/futex.h>

#if defined(__aarch64__)
#include <arm_neon.h>
#elif defined(__x86_64__)
#include <xmmintrin.h>
#endif

#if defined(__ANDROID__)
#include <android/log.h>
#endif

#if !defined(TETO_BENCH_STANDALONE_MAIN)
#include <jni.h>
#endif

#pragma STDC FENV_ACCESS ON

namespace teto_bench {

constexpr int kSuiteVersion = 1;
constexpr const char* kDefaultOutPath = "/data/local/tmp/teto_bench_result.json";

static void log_line(const char* fmt, ...) {
  char buf[1024];
  va_list ap;
  va_start(ap, fmt);
  vsnprintf(buf, sizeof(buf), fmt, ap);
  va_end(ap);
#if defined(__ANDROID__)
  __android_log_print(ANDROID_LOG_INFO, "TetoBench", "%s", buf);
#endif
#if defined(TETO_BENCH_STANDALONE_MAIN)
  std::fprintf(stdout, "%s\n", buf);
  std::fflush(stdout);
#endif
}

static inline uint64_t now_ns() {
  struct timespec ts {};
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return static_cast<uint64_t>(ts.tv_sec) * 1000000000ULL + static_cast<uint64_t>(ts.tv_nsec);
}

static inline uint64_t fnv1a_step(uint64_t h, uint64_t v) {
  h ^= v;
  h *= 1099511628211ULL;
  return h;
}

static inline uint64_t fnv1a_bytes(const void* data, size_t len, uint64_t seed = 14695981039346656037ULL) {
  const auto* p = static_cast<const uint8_t*>(data);
  uint64_t h = seed;
  for (size_t i = 0; i < len; ++i) {
    h ^= p[i];
    h *= 1099511628211ULL;
  }
  return h;
}

static inline uint32_t float_bits(float f) {
  uint32_t u = 0;
  std::memcpy(&u, &f, sizeof(u));
  return u;
}

static inline uint64_t double_bits(double d) {
  uint64_t u = 0;
  std::memcpy(&u, &d, sizeof(u));
  return u;
}

template <typename T>
static inline void do_not_optimize(T const& val) {
  asm volatile("" : : "r,m"(val) : "memory");
}

struct XorShift64 {
  uint64_t s;
  explicit XorShift64(uint64_t seed) : s(seed ? seed : 0x9E3779B97F4A7C15ULL) {}
  uint64_t next() {
    uint64_t x = s;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    s = x;
    return x;
  }
  float next_f32() {
    return static_cast<float>((next() >> 40) & 0xFFFFFFu) / 16777216.0f;
  }
  float next_range(float lo, float hi) {
    return lo + (hi - lo) * next_f32();
  }
};

struct KernelPassResult {
  uint64_t checksum = 0;
  uint64_t ops = 0;
  bool sanity_ok = true;
};

struct KernelBenchReport {
  std::string name;
  double first_pass_ms = 0.0;
  double median_ms = 0.0;
  double min_ms = 0.0;
  double mean_ms = 0.0;
  double max_ms = 0.0;
  uint64_t ops = 0;
  double ops_per_sec = 0.0;
  uint64_t checksum = 0;
  bool sanity_ok = true;
};

struct CompatReport {
  std::string name;
  bool passed = false;
  std::string detail;
};

// ---------------------------------------------------------------------------
// Kernel 1: mat4_skinning (4096 vertices x 4 bones, NEON/SSE + scalar FP)
// ---------------------------------------------------------------------------
namespace k_skinning {

constexpr size_t kNumVerts = 4096;
constexpr size_t kNumBones = 64;
constexpr size_t kPassesPerIter = 240;

struct alignas(16) Mat4 {
  float c[4][4];  // column-major
};

struct alignas(16) VertexIn {
  float pos[4];
  float norm[4];
  uint16_t bone_idx[4];
  float bone_w[4];
};

struct alignas(16) VertexOut {
  float pos[4];
  float norm[4];
};

struct State {
  std::vector<Mat4> bones;
  std::vector<VertexIn> src;
  std::vector<VertexOut> dst;

  State() : bones(kNumBones), src(kNumVerts), dst(kNumVerts) {
    XorShift64 rng(0x51C0FFEE12345678ULL);
    for (size_t b = 0; b < kNumBones; ++b) {
      float ang = static_cast<float>(b) * 0.137f;
      float ca = std::cos(ang);
      float sa = std::sin(ang);
      float tx = rng.next_range(-2.0f, 2.0f);
      float ty = rng.next_range(-2.0f, 2.0f);
      float tz = rng.next_range(-2.0f, 2.0f);
      Mat4 m {};
      m.c[0][0] = ca;   m.c[0][1] = sa;  m.c[0][2] = 0.0f; m.c[0][3] = 0.0f;
      m.c[1][0] = -sa;  m.c[1][1] = ca;  m.c[1][2] = 0.0f; m.c[1][3] = 0.0f;
      m.c[2][0] = 0.0f; m.c[2][1] = 0.0f; m.c[2][2] = 1.0f; m.c[2][3] = 0.0f;
      m.c[3][0] = tx;   m.c[3][1] = ty;  m.c[3][2] = tz;   m.c[3][3] = 1.0f;
      bones[b] = m;
    }
    for (size_t i = 0; i < kNumVerts; ++i) {
      VertexIn& v = src[i];
      v.pos[0] = rng.next_range(-10.0f, 10.0f);
      v.pos[1] = rng.next_range(-10.0f, 10.0f);
      v.pos[2] = rng.next_range(-10.0f, 10.0f);
      v.pos[3] = 1.0f;
      float nx = rng.next_range(-1.0f, 1.0f);
      float ny = rng.next_range(-1.0f, 1.0f);
      float nz = rng.next_range(-1.0f, 1.0f);
      float inv_len = 1.0f / std::sqrt(nx * nx + ny * ny + nz * nz + 1e-6f);
      v.norm[0] = nx * inv_len;
      v.norm[1] = ny * inv_len;
      v.norm[2] = nz * inv_len;
      v.norm[3] = 0.0f;
      float wsum = 0.0f;
      for (int k = 0; k < 4; ++k) {
        v.bone_idx[k] = static_cast<uint16_t>(rng.next() % kNumBones);
        v.bone_w[k] = rng.next_range(0.05f, 1.0f);
        wsum += v.bone_w[k];
      }
      for (int k = 0; k < 4; ++k) {
        v.bone_w[k] /= wsum;
      }
    }
  }
};

__attribute__((noinline))
static void skin_pass(const Mat4* __restrict bones,
                      const VertexIn* __restrict src,
                      VertexOut* __restrict dst,
                      size_t count,
                      float phase) {
  for (size_t i = 0; i < count; ++i) {
    const VertexIn& v = src[i];
#if defined(__aarch64__)
    float32x4_t p = vld1q_f32(v.pos);
    float32x4_t n = vld1q_f32(v.norm);
    float32x4_t acc_p = vdupq_n_f32(0.0f);
    float32x4_t acc_n = vdupq_n_f32(0.0f);
    for (int k = 0; k < 4; ++k) {
      const Mat4& m = bones[v.bone_idx[k]];
      float32x4_t c0 = vld1q_f32(m.c[0]);
      float32x4_t c1 = vld1q_f32(m.c[1]);
      float32x4_t c2 = vld1q_f32(m.c[2]);
      float32x4_t c3 = vld1q_f32(m.c[3]);
      float32x4_t tp = vmulq_laneq_f32(c0, p, 0);
      tp = vmlaq_laneq_f32(tp, c1, p, 1);
      tp = vmlaq_laneq_f32(tp, c2, p, 2);
      tp = vmlaq_laneq_f32(tp, c3, p, 3);
      float32x4_t tn = vmulq_laneq_f32(c0, n, 0);
      tn = vmlaq_laneq_f32(tn, c1, n, 1);
      tn = vmlaq_laneq_f32(tn, c2, n, 2);
      float32x4_t w = vdupq_n_f32(v.bone_w[k]);
      acc_p = vmlaq_f32(acc_p, tp, w);
      acc_n = vmlaq_f32(acc_n, tn, w);
    }
    vst1q_f32(dst[i].pos, acc_p);
    vst1q_f32(dst[i].norm, acc_n);
#elif defined(__x86_64__)
    __m128 p = _mm_loadu_ps(v.pos);
    __m128 n = _mm_loadu_ps(v.norm);
    __m128 acc_p = _mm_setzero_ps();
    __m128 acc_n = _mm_setzero_ps();
    __m128 px = _mm_shuffle_ps(p, p, _MM_SHUFFLE(0, 0, 0, 0));
    __m128 py = _mm_shuffle_ps(p, p, _MM_SHUFFLE(1, 1, 1, 1));
    __m128 pz = _mm_shuffle_ps(p, p, _MM_SHUFFLE(2, 2, 2, 2));
    __m128 pw = _mm_shuffle_ps(p, p, _MM_SHUFFLE(3, 3, 3, 3));
    __m128 nx = _mm_shuffle_ps(n, n, _MM_SHUFFLE(0, 0, 0, 0));
    __m128 ny = _mm_shuffle_ps(n, n, _MM_SHUFFLE(1, 1, 1, 1));
    __m128 nz = _mm_shuffle_ps(n, n, _MM_SHUFFLE(2, 2, 2, 2));
    for (int k = 0; k < 4; ++k) {
      const Mat4& m = bones[v.bone_idx[k]];
      __m128 c0 = _mm_loadu_ps(m.c[0]);
      __m128 c1 = _mm_loadu_ps(m.c[1]);
      __m128 c2 = _mm_loadu_ps(m.c[2]);
      __m128 c3 = _mm_loadu_ps(m.c[3]);
      __m128 tp = _mm_add_ps(
          _mm_add_ps(_mm_mul_ps(c0, px), _mm_mul_ps(c1, py)),
          _mm_add_ps(_mm_mul_ps(c2, pz), _mm_mul_ps(c3, pw)));
      __m128 tn = _mm_add_ps(
          _mm_add_ps(_mm_mul_ps(c0, nx), _mm_mul_ps(c1, ny)),
          _mm_mul_ps(c2, nz));
      __m128 w = _mm_set1_ps(v.bone_w[k]);
      acc_p = _mm_add_ps(acc_p, _mm_mul_ps(tp, w));
      acc_n = _mm_add_ps(acc_n, _mm_mul_ps(tn, w));
    }
    _mm_storeu_ps(dst[i].pos, acc_p);
    _mm_storeu_ps(dst[i].norm, acc_n);
#else
    float ap[4] = {0, 0, 0, 0};
    float an[4] = {0, 0, 0, 0};
    for (int k = 0; k < 4; ++k) {
      const Mat4& m = bones[v.bone_idx[k]];
      float w = v.bone_w[k];
      for (int r = 0; r < 4; ++r) {
        ap[r] += w * (m.c[0][r] * v.pos[0] + m.c[1][r] * v.pos[1] +
                      m.c[2][r] * v.pos[2] + m.c[3][r] * v.pos[3]);
        an[r] += w * (m.c[0][r] * v.norm[0] + m.c[1][r] * v.norm[1] +
                      m.c[2][r] * v.norm[2]);
      }
    }
    std::memcpy(dst[i].pos, ap, sizeof(ap));
    std::memcpy(dst[i].norm, an, sizeof(an));
#endif
    // Scalar FP normal normalization + phase bias (matches Unity vertex post-step)
    float nx_s = dst[i].norm[0];
    float ny_s = dst[i].norm[1];
    float nz_s = dst[i].norm[2];
    float inv_l = 1.0f / std::sqrt(nx_s * nx_s + ny_s * ny_s + nz_s * nz_s + 1e-6f);
    dst[i].norm[0] = nx_s * inv_l;
    dst[i].norm[1] = ny_s * inv_l;
    dst[i].norm[2] = nz_s * inv_l;
    dst[i].pos[3] = phase;
  }
}

static KernelPassResult run(State& st) {
  for (size_t p = 0; p < kPassesPerIter; ++p) {
    skin_pass(st.bones.data(), st.src.data(), st.dst.data(), kNumVerts,
              1.0f + static_cast<float>(p) * 0.001f);
  }
  uint64_t h = 14695981039346656037ULL;
  bool ok = true;
  for (size_t i = 0; i < kNumVerts; ++i) {
    for (int j = 0; j < 3; ++j) {
      float pv = st.dst[i].pos[j];
      float nv = st.dst[i].norm[j];
      if (!std::isfinite(pv) || !std::isfinite(nv)) ok = false;
      h = fnv1a_step(h, float_bits(pv));
      h = fnv1a_step(h, float_bits(nv));
    }
  }
  return {h, static_cast<uint64_t>(kNumVerts) * kPassesPerIter, ok};
}

}  // namespace k_skinning

// ---------------------------------------------------------------------------
// Kernel 2: bvh_raycast (3D ray-AABB + ray-sphere BVH traversal, branchy + FCMP/FCSEL)
// ---------------------------------------------------------------------------
namespace k_bvh {

constexpr int kNumSpheres = 256;
constexpr int kNumRays = 4096;
constexpr int kPassesPerIter = 8;

struct Vec3 {
  float x, y, z;
};

struct Sphere {
  Vec3 c;
  float r;
  uint32_t id;
};

struct BvhNode {
  Vec3 bmin;
  Vec3 bmax;
  int32_t left;   // -1 for leaf
  int32_t right;  // sphere index for leaf
};

struct Ray {
  Vec3 o;
  Vec3 d;
  Vec3 inv_d;
};

struct State {
  std::vector<Sphere> spheres;
  std::vector<BvhNode> nodes;
  std::vector<Ray> rays;
  int root = 0;

  static int build_node(std::vector<Sphere>& sp, std::vector<BvhNode>& nodes,
                        std::vector<int>& idx, int lo, int hi, int depth) {
    int cur = static_cast<int>(nodes.size());
    nodes.push_back({});
    Vec3 mn {1e30f, 1e30f, 1e30f};
    Vec3 mx {-1e30f, -1e30f, -1e30f};
    for (int i = lo; i < hi; ++i) {
      const Sphere& s = sp[idx[i]];
      mn.x = std::min(mn.x, s.c.x - s.r);
      mn.y = std::min(mn.y, s.c.y - s.r);
      mn.z = std::min(mn.z, s.c.z - s.r);
      mx.x = std::max(mx.x, s.c.x + s.r);
      mx.y = std::max(mx.y, s.c.y + s.r);
      mx.z = std::max(mx.z, s.c.z + s.r);
    }
    if (hi - lo == 1) {
      nodes[cur] = {mn, mx, -1, idx[lo]};
      return cur;
    }
    int axis = depth % 3;
    int mid = lo + (hi - lo) / 2;
    std::nth_element(idx.begin() + lo, idx.begin() + mid, idx.begin() + hi,
                     [&](int a, int b) {
                       const Vec3& ca = sp[a].c;
                       const Vec3& cb = sp[b].c;
                       float va = (axis == 0) ? ca.x : (axis == 1 ? ca.y : ca.z);
                       float vb = (axis == 0) ? cb.x : (axis == 1 ? cb.y : cb.z);
                       return va < vb;
                     });
    int l = build_node(sp, nodes, idx, lo, mid, depth + 1);
    int r = build_node(sp, nodes, idx, mid, hi, depth + 1);
    nodes[cur] = {mn, mx, l, r};
    return cur;
  }

  State() {
    XorShift64 rng(0xB471C0DE99887766ULL);
    spheres.resize(kNumSpheres);
    std::vector<int> idx(kNumSpheres);
    for (int i = 0; i < kNumSpheres; ++i) {
      spheres[i] = {
          {rng.next_range(-20.0f, 20.0f), rng.next_range(-20.0f, 20.0f), rng.next_range(-20.0f, 20.0f)},
          rng.next_range(0.6f, 2.2f),
          static_cast<uint32_t>(i + 1)};
      idx[i] = i;
    }
    nodes.reserve(kNumSpheres * 2);
    root = build_node(spheres, nodes, idx, 0, kNumSpheres, 0);

    rays.resize(kNumRays);
    for (int i = 0; i < kNumRays; ++i) {
      Vec3 o {rng.next_range(-28.0f, 28.0f), rng.next_range(-28.0f, 28.0f), rng.next_range(-28.0f, 28.0f)};
      Vec3 target {rng.next_range(-14.0f, 14.0f), rng.next_range(-14.0f, 14.0f), rng.next_range(-14.0f, 14.0f)};
      Vec3 d {target.x - o.x, target.y - o.y, target.z - o.z};
      float len = std::sqrt(d.x * d.x + d.y * d.y + d.z * d.z + 1e-12f);
      d.x /= len;
      d.y /= len;
      d.z /= len;
      auto safe_inv = [](float v) { return (std::fabs(v) < 1e-7f) ? (v < 0 ? -1e7f : 1e7f) : (1.0f / v); };
      rays[i] = {o, d, {safe_inv(d.x), safe_inv(d.y), safe_inv(d.z)}};
    }
  }
};

static inline bool intersect_aabb(const Ray& r, const BvhNode& n, float t_max) {
  float tx1 = (n.bmin.x - r.o.x) * r.inv_d.x;
  float tx2 = (n.bmax.x - r.o.x) * r.inv_d.x;
  float tmin = tx1 < tx2 ? tx1 : tx2;
  float tmax = tx1 > tx2 ? tx1 : tx2;

  float ty1 = (n.bmin.y - r.o.y) * r.inv_d.y;
  float ty2 = (n.bmax.y - r.o.y) * r.inv_d.y;
  float tymin = ty1 < ty2 ? ty1 : ty2;
  float tymax = ty1 > ty2 ? ty1 : ty2;
  tmin = tymin > tmin ? tymin : tmin;
  tmax = tymax < tmax ? tymax : tmax;

  float tz1 = (n.bmin.z - r.o.z) * r.inv_d.z;
  float tz2 = (n.bmax.z - r.o.z) * r.inv_d.z;
  float tzmin = tz1 < tz2 ? tz1 : tz2;
  float tzmax = tz1 > tz2 ? tz1 : tz2;
  tmin = tzmin > tmin ? tzmin : tmin;
  tmax = tzmax < tmax ? tzmax : tmax;

  return tmax >= (tmin > 0.0f ? tmin : 0.0f) && tmin < t_max;
}

__attribute__((noinline))
static uint32_t trace_ray(const BvhNode* nodes, const Sphere* spheres, int root, const Ray& r, float& out_t) {
  int stack[64];
  int sp = 0;
  stack[sp++] = root;
  float best_t = 1e30f;
  uint32_t best_id = 0;
  while (sp > 0) {
    const BvhNode& node = nodes[stack[--sp]];
    if (!intersect_aabb(r, node, best_t)) continue;
    if (node.left < 0) {
      const Sphere& s = spheres[node.right];
      float ocx = r.o.x - s.c.x;
      float ocy = r.o.y - s.c.y;
      float ocz = r.o.z - s.c.z;
      float b = ocx * r.d.x + ocy * r.d.y + ocz * r.d.z;
      float c = ocx * ocx + ocy * ocy + ocz * ocz - s.r * s.r;
      float disc = b * b - c;
      if (disc > 0.0f) {
        float t = -b - std::sqrt(disc);
        if (t > 1e-4f && t < best_t) {
          best_t = t;
          best_id = s.id;
        }
      }
    } else {
      stack[sp++] = node.left;
      stack[sp++] = node.right;
    }
  }
  out_t = best_t;
  return best_id;
}

static KernelPassResult run(const State& st) {
  uint64_t h = 14695981039346656037ULL;
  uint64_t hits = 0;
  for (int p = 0; p < kPassesPerIter; ++p) {
    for (int i = 0; i < kNumRays; ++i) {
      float t = 0.0f;
      uint32_t id = trace_ray(st.nodes.data(), st.spheres.data(), st.root, st.rays[i], t);
      if (id != 0) {
        ++hits;
        h = fnv1a_step(h, (static_cast<uint64_t>(id) << 32) | float_bits(t));
      } else {
        h = fnv1a_step(h, static_cast<uint64_t>(i) + 1);
      }
    }
  }
  return {h, static_cast<uint64_t>(kNumRays) * kPassesPerIter, hits > 0};
}

}  // namespace k_bvh

// ---------------------------------------------------------------------------
// Kernel 3: il2cpp_vtable (16-class polymorphic virtual + interface dispatch)
// ---------------------------------------------------------------------------
namespace k_vtable {

constexpr size_t kNumObjects = 2048;
constexpr size_t kTicksPerIter = 120;

struct Context {
  uint64_t acc;
  uint64_t tick;
};

struct ICombatBehavior {
  virtual ~ICombatBehavior() = default;
  virtual uint64_t evaluate(uint64_t seed) const = 0;
};

struct BaseEntity {
  uint64_t state = 0;
  explicit BaseEntity(uint64_t s) : state(s) {}
  virtual ~BaseEntity() = default;
  virtual uint64_t step(Context& ctx) = 0;
  virtual const ICombatBehavior* as_combat() const = 0;
};

template <int ID>
struct ConcreteEntity final : public BaseEntity, public ICombatBehavior {
  uint64_t coeff;
  ConcreteEntity(uint64_t s, uint64_t c) : BaseEntity(s), coeff(c) {}

  __attribute__((noinline))
  uint64_t step(Context& ctx) override {
    uint64_t x = state ^ (ctx.tick * (ID + 3ULL));
    x = (x * (0x9E3779B185EBCA87ULL + ID * 131ULL)) ^ (x >> ((ID & 7) + 5));
    if constexpr ((ID & 3) == 0) {
      x += coeff ^ (ctx.acc >> 3);
    } else if constexpr ((ID & 3) == 1) {
      x ^= (coeff << 1) + ctx.acc;
    } else if constexpr ((ID & 3) == 2) {
      x = ((x << 7) | (x >> 57)) + coeff;
    } else {
      x = (x ^ 0xA5A55A5AA5A55A5AULL) + coeff * (ID + 1ULL);
    }
    state = x;
    ctx.acc ^= x;
    return x;
  }

  __attribute__((noinline))
  uint64_t evaluate(uint64_t seed) const override {
    uint64_t y = (seed * 0x9E3779B185EBCA87ULL) ^ (state >> 7) ^ (coeff + static_cast<uint64_t>(ID) * 0x10001ULL);
    y ^= (y >> 11);
    y *= (0x517CC1B727220A95ULL + ID * 17ULL);
    return y ^ (y >> 19);
  }

  __attribute__((noinline))
  const ICombatBehavior* as_combat() const override {
    return this;
  }
};

static std::unique_ptr<BaseEntity> make_entity(int kind, uint64_t s, uint64_t c) {
  switch (kind & 15) {
    case 0:  return std::make_unique<ConcreteEntity<0>>(s, c);
    case 1:  return std::make_unique<ConcreteEntity<1>>(s, c);
    case 2:  return std::make_unique<ConcreteEntity<2>>(s, c);
    case 3:  return std::make_unique<ConcreteEntity<3>>(s, c);
    case 4:  return std::make_unique<ConcreteEntity<4>>(s, c);
    case 5:  return std::make_unique<ConcreteEntity<5>>(s, c);
    case 6:  return std::make_unique<ConcreteEntity<6>>(s, c);
    case 7:  return std::make_unique<ConcreteEntity<7>>(s, c);
    case 8:  return std::make_unique<ConcreteEntity<8>>(s, c);
    case 9:  return std::make_unique<ConcreteEntity<9>>(s, c);
    case 10: return std::make_unique<ConcreteEntity<10>>(s, c);
    case 11: return std::make_unique<ConcreteEntity<11>>(s, c);
    case 12: return std::make_unique<ConcreteEntity<12>>(s, c);
    case 13: return std::make_unique<ConcreteEntity<13>>(s, c);
    case 14: return std::make_unique<ConcreteEntity<14>>(s, c);
    default: return std::make_unique<ConcreteEntity<15>>(s, c);
  }
}

struct State {
  std::vector<std::unique_ptr<BaseEntity>> owned;
  std::vector<BaseEntity*> ptrs;
  std::vector<uint64_t> initial_states;

  State() {
    XorShift64 rng(0x112C00FF1234ABCDULL);
    owned.reserve(kNumObjects);
    ptrs.reserve(kNumObjects);
    initial_states.reserve(kNumObjects);
    for (size_t i = 0; i < kNumObjects; ++i) {
      uint64_t s = rng.next();
      uint64_t c = rng.next() | 1ULL;
      int kind = static_cast<int>(rng.next() & 15);
      owned.push_back(make_entity(kind, s, c));
      ptrs.push_back(owned.back().get());
      initial_states.push_back(s);
    }
  }

  void reset() {
    for (size_t i = 0; i < kNumObjects; ++i) {
      ptrs[i]->state = initial_states[i];
    }
  }
};

__attribute__((noinline))
static uint64_t dispatch_tick(BaseEntity* const* ptrs, size_t n, Context& ctx) {
  uint64_t sum = 0;
  for (size_t i = 0; i < n; ++i) {
    BaseEntity* e = ptrs[i];
    uint64_t v = e->step(ctx);
    const ICombatBehavior* cb = e->as_combat();
    sum += cb->evaluate(v);
  }
  return sum;
}

static KernelPassResult run(State& st) {
  st.reset();
  Context ctx {0x123456789ABCDEF0ULL, 0};
  uint64_t total = 14695981039346656037ULL;
  for (size_t t = 0; t < kTicksPerIter; ++t) {
    ctx.tick = t + 1;
    total = fnv1a_step(total, dispatch_tick(st.ptrs.data(), st.ptrs.size(), ctx));
  }
  return {fnv1a_step(total, ctx.acc),
          static_cast<uint64_t>(kNumObjects) * kTicksPerIter * 3ULL,
          total != 0};
}

}  // namespace k_vtable

// ---------------------------------------------------------------------------
// Kernel 4: struct_tree_walk (AST/object graph traversal & serialization)
// ---------------------------------------------------------------------------
namespace k_tree {

constexpr size_t kNumNodes = 4096;
constexpr size_t kPassesPerIter = 64;

struct NodeMeta {
  uint64_t tag;
  uint64_t hash;
  uint32_t depth;
  uint32_t weight;
};

struct AstNode {
  uint32_t kind;
  uint32_t flags;
  uint64_t id;
  uint64_t payload[4];
  NodeMeta meta;
  AstNode* left;
  AstNode* right;
  AstNode* extra;
};

struct State {
  std::vector<std::unique_ptr<AstNode>> pool;
  AstNode* root = nullptr;
  std::vector<uint8_t> out_buf;

  State() {
    XorShift64 rng(0xA577EE1234567890ULL);
    pool.resize(kNumNodes);
    for (size_t i = 0; i < kNumNodes; ++i) {
      auto n = std::make_unique<AstNode>();
      n->kind = static_cast<uint32_t>(rng.next() & 7);
      n->flags = static_cast<uint32_t>(rng.next() & 0xFFFF);
      n->id = i + 1;
      for (int k = 0; k < 4; ++k) n->payload[k] = rng.next();
      n->meta = {rng.next(), rng.next(), 0, static_cast<uint32_t>((rng.next() % 100) + 1)};
      n->left = nullptr;
      n->right = nullptr;
      n->extra = nullptr;
      pool[i] = std::move(n);
    }
    // Shuffle pointer topology to enforce true pointer chasing
    std::vector<size_t> order(kNumNodes);
    std::iota(order.begin(), order.end(), 0);
    for (size_t i = kNumNodes - 1; i > 0; --i) {
      size_t j = rng.next() % (i + 1);
      std::swap(order[i], order[j]);
    }
    for (size_t i = 0; i < kNumNodes; ++i) {
      size_t idx = order[i];
      size_t l = 2 * i + 1;
      size_t r = 2 * i + 2;
      if (l < kNumNodes) pool[idx]->left = pool[order[l]].get();
      if (r < kNumNodes) pool[idx]->right = pool[order[r]].get();
      pool[idx]->extra = pool[order[(i * 7 + 13) % kNumNodes]].get();
    }
    root = pool[order[0]].get();
    out_buf.resize(kNumNodes * 32);
  }
};

struct SerializeRecord {
  uint64_t a, b, c, d;
};

__attribute__((noinline))
static size_t walk_serialize(const AstNode* node, uint32_t depth,
                             SerializeRecord* out, size_t pos, size_t cap) {
  if (!node || pos >= cap) return pos;
  // Straight-line struct loads/stores (LDP/STP heavy)
  uint64_t p0 = node->payload[0];
  uint64_t p1 = node->payload[1];
  uint64_t p2 = node->payload[2];
  uint64_t p3 = node->payload[3];
  uint64_t ex = node->extra ? node->extra->meta.hash : 0ULL;

  SerializeRecord rec {};
  rec.a = (static_cast<uint64_t>(node->kind) << 32) | node->flags | (static_cast<uint64_t>(depth) << 48);
  rec.b = (p0 ^ p1) + node->id + node->meta.tag;
  rec.c = (p2 + p3) ^ ex;
  rec.d = (node->meta.hash * 0x100000001B3ULL) ^ static_cast<uint64_t>(node->meta.weight);
  out[pos++] = rec;

  pos = walk_serialize(node->left, depth + 1, out, pos, cap);
  pos = walk_serialize(node->right, depth + 1, out, pos, cap);
  return pos;
}

static KernelPassResult run(State& st) {
  auto* recs = reinterpret_cast<SerializeRecord*>(st.out_buf.data());
  uint64_t h = 14695981039346656037ULL;
  size_t total_nodes = 0;
  for (size_t p = 0; p < kPassesPerIter; ++p) {
    size_t written = walk_serialize(st.root, static_cast<uint32_t>(p), recs, 0, kNumNodes);
    total_nodes += written;
    h = fnv1a_bytes(st.out_buf.data(), written * sizeof(SerializeRecord), h);
  }
  return {h, total_nodes, total_nodes == kNumNodes * kPassesPerIter};
}

}  // namespace k_tree

// ---------------------------------------------------------------------------
// Kernel 5: short_loops_mix (tight <20-insn loops: memcpy, CRC32, dot8, UTF-8)
// ---------------------------------------------------------------------------
namespace k_short_loops {

constexpr size_t kBufSize = 16384;
constexpr size_t kRounds = 160;

struct State {
  std::vector<uint8_t> src;
  std::vector<uint8_t> dst;
  std::vector<uint8_t> utf8;
  std::vector<float> a;
  std::vector<float> b;
  uint32_t crc_table[256] {};

  State() : src(kBufSize), dst(kBufSize), utf8(kBufSize), a(kBufSize / 4), b(kBufSize / 4) {
    XorShift64 rng(0x54087100BEEFCAF1ULL);
    for (size_t i = 0; i < kBufSize; ++i) {
      src[i] = static_cast<uint8_t>(rng.next() & 0xFF);
    }
    // Build valid mixed ASCII + 2-byte + 3-byte + 4-byte UTF-8 text buffer
    size_t pos = 0;
    while (pos + 4 <= kBufSize) {
      uint64_t r = rng.next() % 10;
      if (r < 6) {
        utf8[pos++] = static_cast<uint8_t>(0x20 + (rng.next() % 95));
      } else if (r < 8) {
        utf8[pos++] = static_cast<uint8_t>(0xC2 + (rng.next() % 30));
        utf8[pos++] = static_cast<uint8_t>(0x80 + (rng.next() % 64));
      } else if (r < 9) {
        utf8[pos++] = static_cast<uint8_t>(0xE1 + (rng.next() % 12));
        utf8[pos++] = static_cast<uint8_t>(0x80 + (rng.next() % 64));
        utf8[pos++] = static_cast<uint8_t>(0x80 + (rng.next() % 64));
      } else {
        utf8[pos++] = 0xF0;
        utf8[pos++] = static_cast<uint8_t>(0x90 + (rng.next() % 48));
        utf8[pos++] = static_cast<uint8_t>(0x80 + (rng.next() % 64));
        utf8[pos++] = static_cast<uint8_t>(0x80 + (rng.next() % 64));
      }
    }
    while (pos < kBufSize) utf8[pos++] = 'A';

    for (size_t i = 0; i < a.size(); ++i) {
      a[i] = rng.next_range(-1.0f, 1.0f);
      b[i] = rng.next_range(-1.0f, 1.0f);
    }
    for (uint32_t i = 0; i < 256; ++i) {
      uint32_t c = i;
      for (int k = 0; k < 8; ++k) {
        c = (c & 1u) ? (0xEDB88320u ^ (c >> 1)) : (c >> 1);
      }
      crc_table[i] = c;
    }
  }
};

// Prevent compiler from turning this tight loop into a libc memcpy call.
__attribute__((noinline))
static void tight_copy_u64(uint64_t* __restrict dst, const uint64_t* __restrict src, size_t n) {
  for (size_t i = 0; i < n; ++i) {
    uint64_t v = src[i];
    asm volatile("" : "+r"(v));
    dst[i] = v;
  }
}

__attribute__((noinline))
static uint32_t tight_crc32(const uint8_t* data, size_t n, const uint32_t* table, uint32_t init) {
  uint32_t c = init;
  for (size_t i = 0; i < n; ++i) {
    c = table[(c ^ data[i]) & 0xFFu] ^ (c >> 8);
  }
  return c;
}

__attribute__((noinline))
static float tight_dot8(const float* a, const float* b) {
  float s = 0.0f;
#if defined(__clang__)
#pragma clang loop vectorize(disable) unroll(disable)
#endif
  for (int i = 0; i < 8; ++i) {
    float p = a[i] * b[i];
#if defined(__aarch64__)
    asm volatile("" : "+w"(p));
#elif defined(__x86_64__)
    asm volatile("" : "+x"(p));
#else
    asm volatile("" : "+m"(p));
#endif
    s += p;
  }
  return s;
}

__attribute__((noinline))
static uint64_t tight_utf8_count(const uint8_t* s, size_t n) {
  uint64_t cp = 0;
#if defined(__clang__)
#pragma clang loop vectorize(disable) unroll(disable)
#endif
  for (size_t i = 0; i < n; ++i) {
    uint8_t b = s[i];
    if ((b & 0xC0u) != 0x80u) {
      ++cp;
    }
  }
  return cp;
}

static KernelPassResult run(State& st) {
  uint32_t crc = 0xFFFFFFFFu;
  uint64_t cp_total = 0;
  double dot_acc = 0.0;
  const size_t n_u64 = kBufSize / sizeof(uint64_t);
  const size_t n_vec = st.a.size();
  for (size_t r = 0; r < kRounds; ++r) {
    tight_copy_u64(reinterpret_cast<uint64_t*>(st.dst.data()),
                   reinterpret_cast<const uint64_t*>(st.src.data()),
                   n_u64);
    crc = tight_crc32(st.dst.data(), kBufSize, st.crc_table, crc);
    cp_total += tight_utf8_count(st.utf8.data(), kBufSize);
    for (size_t i = 0; i + 8 <= n_vec; i += 8) {
      dot_acc += static_cast<double>(tight_dot8(st.a.data() + i, st.b.data() + i));
    }
  }
  uint64_t h = fnv1a_step(14695981039346656037ULL, crc);
  h = fnv1a_step(h, cp_total);
  h = fnv1a_step(h, static_cast<uint64_t>(std::llround(dot_acc * 1024.0)));
  return {h, static_cast<uint64_t>(kRounds) * (n_u64 + kBufSize * 2 + n_vec / 8),
          std::isfinite(dot_acc) && cp_total > 0};
}

}  // namespace k_short_loops

// ---------------------------------------------------------------------------
// Kernel 6: mt_atomics_4t (4-thread contended atomics + release/acquire ring)
// ---------------------------------------------------------------------------
namespace k_mt_atomics {

constexpr int kNumThreads = 4;
constexpr uint64_t kContendedIters = 100000;
constexpr uint64_t kRingItemsPerPair = 60000;
constexpr size_t kRingCap = 256;

struct alignas(64) SpscRing {
  alignas(64) std::atomic<uint64_t> head {0};
  alignas(64) std::atomic<uint64_t> tail {0};
  uint64_t slots[kRingCap] {};
};

static KernelPassResult run() {
  // Phase A: 4 threads on shared contended counter + CAS counter
  alignas(64) std::atomic<uint64_t> shared_fetch {0};
  alignas(64) std::atomic<uint64_t> shared_cas {0};
  alignas(64) std::atomic<int> ready {0};
  alignas(64) std::atomic<bool> go {false};

  std::vector<std::thread> workers;
  workers.reserve(kNumThreads);
  for (int t = 0; t < kNumThreads; ++t) {
    workers.emplace_back([&, t]() {
      ready.fetch_add(1, std::memory_order_acq_rel);
      while (!go.load(std::memory_order_acquire)) {
      }
      for (uint64_t i = 0; i < kContendedIters; ++i) {
        shared_fetch.fetch_add(1, std::memory_order_acq_rel);
        uint64_t cur = shared_cas.load(std::memory_order_relaxed);
        while (!shared_cas.compare_exchange_weak(cur, cur + 1 + (t & 1),
                                                 std::memory_order_acq_rel,
                                                 std::memory_order_relaxed)) {
        }
      }
    });
  }
  while (ready.load(std::memory_order_acquire) < kNumThreads) {
    std::this_thread::yield();
  }
  go.store(true, std::memory_order_release);
  for (auto& th : workers) th.join();

  // Phase B: 2 producer / 2 consumer release-acquire ring pairs (4 threads total)
  SpscRing rings[2];
  std::atomic<uint64_t> consumer_sum[2] {{0}, {0}};
  std::vector<std::thread> pc;
  pc.reserve(4);
  for (int p = 0; p < 2; ++p) {
    pc.emplace_back([&, p]() {
      auto& r = rings[p];
      for (uint64_t i = 1; i <= kRingItemsPerPair; ++i) {
        uint64_t h = r.head.load(std::memory_order_relaxed);
        while (h - r.tail.load(std::memory_order_acquire) >= kRingCap) {
        }
        r.slots[h & (kRingCap - 1)] = i * (static_cast<uint64_t>(p) + 3ULL);
        r.head.store(h + 1, std::memory_order_release);
      }
    });
    pc.emplace_back([&, p]() {
      auto& r = rings[p];
      uint64_t local_sum = 0;
      for (uint64_t i = 1; i <= kRingItemsPerPair; ++i) {
        uint64_t tl = r.tail.load(std::memory_order_relaxed);
        while (r.head.load(std::memory_order_acquire) == tl) {
        }
        local_sum += r.slots[tl & (kRingCap - 1)];
        r.tail.store(tl + 1, std::memory_order_release);
      }
      consumer_sum[p].store(local_sum, std::memory_order_release);
    });
  }
  for (auto& th : pc) th.join();

  const uint64_t expect_fetch = kNumThreads * kContendedIters;
  // Threads 0,2 add +1; threads 1,3 add +2 => average 1.5 => 6 * kContendedIters
  const uint64_t expect_cas = 6ULL * kContendedIters;
  const uint64_t tri = kRingItemsPerPair * (kRingItemsPerPair + 1ULL) / 2ULL;
  const uint64_t expect_c0 = tri * 3ULL;
  const uint64_t expect_c1 = tri * 4ULL;

  const uint64_t got_fetch = shared_fetch.load();
  const uint64_t got_cas = shared_cas.load();
  const uint64_t got_c0 = consumer_sum[0].load();
  const uint64_t got_c1 = consumer_sum[1].load();
  const bool ok = (got_fetch == expect_fetch) && (got_cas == expect_cas) &&
                  (got_c0 == expect_c0) && (got_c1 == expect_c1);

  uint64_t h = fnv1a_step(14695981039346656037ULL, got_fetch);
  h = fnv1a_step(h, got_cas);
  h = fnv1a_step(h, got_c0);
  h = fnv1a_step(h, got_c1);
  return {h, expect_fetch * 2ULL + kRingItemsPerPair * 2ULL, ok};
}

}  // namespace k_mt_atomics

// ---------------------------------------------------------------------------
// Kernel 7: crypto_sha256_crc (SHA-256 block compression + CRC32 + bitmanip)
// ---------------------------------------------------------------------------
namespace k_crypto {

constexpr size_t kDataSize = 131072;  // 128 KiB
constexpr size_t kRounds = 12;

static constexpr uint32_t kShaK[64] = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2};

static inline uint32_t rotr32(uint32_t x, uint32_t n) {
  return (x >> n) | (x << (32 - n));
}

__attribute__((noinline))
static void sha256_compress(uint32_t state[8], const uint8_t block[64]) {
  uint32_t w[64];
  for (int i = 0; i < 16; ++i) {
    w[i] = (static_cast<uint32_t>(block[i * 4]) << 24) |
           (static_cast<uint32_t>(block[i * 4 + 1]) << 16) |
           (static_cast<uint32_t>(block[i * 4 + 2]) << 8) |
           static_cast<uint32_t>(block[i * 4 + 3]);
  }
  for (int i = 16; i < 64; ++i) {
    uint32_t s0 = rotr32(w[i - 15], 7) ^ rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
    uint32_t s1 = rotr32(w[i - 2], 17) ^ rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
    w[i] = w[i - 16] + s0 + w[i - 7] + s1;
  }
  uint32_t a = state[0], b = state[1], c = state[2], d = state[3];
  uint32_t e = state[4], f = state[5], g = state[6], h = state[7];
  for (int i = 0; i < 64; ++i) {
    uint32_t S1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
    uint32_t ch = (e & f) ^ ((~e) & g);
    uint32_t temp1 = h + S1 + ch + kShaK[i] + w[i];
    uint32_t S0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
    uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
    uint32_t temp2 = S0 + maj;
    h = g;
    g = f;
    f = e;
    e = d + temp1;
    d = c;
    c = b;
    b = a;
    a = temp1 + temp2;
  }
  state[0] += a; state[1] += b; state[2] += c; state[3] += d;
  state[4] += e; state[5] += f; state[6] += g; state[7] += h;
}

__attribute__((noinline))
static uint64_t bitmanip_mix(const uint64_t* words, size_t n) {
  uint64_t acc = 0x13579BDF2468ACE0ULL;
  for (size_t i = 0; i < n; ++i) {
    uint64_t v = words[i] ^ acc;
    uint32_t lz = v ? static_cast<uint32_t>(__builtin_clzll(v)) : 64u;
    uint32_t tz = v ? static_cast<uint32_t>(__builtin_ctzll(v)) : 64u;
    uint32_t pc = static_cast<uint32_t>(__builtin_popcountll(v));
    uint64_t sw = __builtin_bswap64(v);
    acc = (sw ^ ((static_cast<uint64_t>(lz) << 16) | (static_cast<uint64_t>(tz) << 8) | pc)) + 0x9E3779B97F4A7C15ULL;
  }
  return acc;
}

struct State {
  std::vector<uint8_t> data;
  uint32_t crc_table[256] {};
  State() : data(kDataSize) {
    XorShift64 rng(0x256C0DEC00112233ULL);
    for (size_t i = 0; i < kDataSize; ++i) data[i] = static_cast<uint8_t>(rng.next() & 0xFF);
    for (uint32_t i = 0; i < 256; ++i) {
      uint32_t c = i;
      for (int k = 0; k < 8; ++k) c = (c & 1u) ? (0x82F63B78u ^ (c >> 1)) : (c >> 1);
      crc_table[i] = c;
    }
  }
};

static KernelPassResult run(const State& st) {
  uint32_t sha[8] = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                     0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19};
  uint32_t crc = 0xFFFFFFFFu;
  uint64_t bm = 0;
  for (size_t r = 0; r < kRounds; ++r) {
    for (size_t off = 0; off < kDataSize; off += 64) {
      sha256_compress(sha, st.data.data() + off);
    }
    for (size_t i = 0; i < kDataSize; ++i) {
      crc = st.crc_table[(crc ^ st.data[i]) & 0xFFu] ^ (crc >> 8);
    }
    bm ^= bitmanip_mix(reinterpret_cast<const uint64_t*>(st.data.data()), kDataSize / 8);
  }
  uint64_t h = fnv1a_bytes(sha, sizeof(sha));
  h = fnv1a_step(h, crc);
  h = fnv1a_step(h, bm);
  return {h, static_cast<uint64_t>(kRounds) * (kDataSize / 64), true};
}

}  // namespace k_crypto

// ---------------------------------------------------------------------------
// Kernel 8: physics_verlet_fp (mixed double/float Verlet + literal pool LDR S/D)
// ---------------------------------------------------------------------------
namespace k_physics {

constexpr size_t kNumParticles = 256;
constexpr size_t kSubsteps = 120;

struct Particle {
  double px, py, pz;
  double ox, oy, oz;
  float inv_mass;
  float radius;
  float restitution;
  float drag;
};

struct State {
  std::vector<Particle> initial;
  std::vector<Particle> cur;

  State() : initial(kNumParticles), cur(kNumParticles) {
    XorShift64 rng(0x94751C5F12340001ULL);
    for (size_t i = 0; i < kNumParticles; ++i) {
      double x = static_cast<double>(rng.next_range(-8.0f, 8.0f));
      double y = static_cast<double>(rng.next_range(0.5f, 12.0f));
      double z = static_cast<double>(rng.next_range(-8.0f, 8.0f));
      double vx = static_cast<double>(rng.next_range(-0.04f, 0.04f));
      double vy = static_cast<double>(rng.next_range(-0.04f, 0.04f));
      double vz = static_cast<double>(rng.next_range(-0.04f, 0.04f));
      initial[i] = {x, y, z, x - vx, y - vy, z - vz,
                    rng.next_range(0.5f, 2.0f),
                    rng.next_range(0.25f, 0.55f),
                    rng.next_range(0.65f, 0.92f),
                    rng.next_range(0.992f, 0.998f)};
    }
  }
};

__attribute__((noinline))
static void verlet_step(Particle* p, size_t n) {
  constexpr double kDt = 0.016666666666666666;
  constexpr double kDt2 = kDt * kDt;
  constexpr double kGravity = -9.80665;
  constexpr float kBoxHalf = 10.25f;
  constexpr float kFloorY = 0.125f;

  // Integrate positions (mix of double and float loads/stores on same struct)
  for (size_t i = 0; i < n; ++i) {
    double damp = static_cast<double>(p[i].drag);
    double vx = (p[i].px - p[i].ox) * damp;
    double vy = (p[i].py - p[i].oy) * damp;
    double vz = (p[i].pz - p[i].oz) * damp;
    p[i].ox = p[i].px;
    p[i].oy = p[i].py;
    p[i].oz = p[i].pz;
    double ay = kGravity * static_cast<double>(p[i].inv_mass) * 0.75;
    p[i].px += vx;
    p[i].py += vy + ay * kDt2;
    p[i].pz += vz;
  }

  // Pairwise soft-core repulsion + collision projection
  for (size_t i = 0; i < n; ++i) {
    for (size_t j = i + 1; j < n; ++j) {
      double dx = p[j].px - p[i].px;
      double dy = p[j].py - p[i].py;
      double dz = p[j].pz - p[i].pz;
      double d2 = dx * dx + dy * dy + dz * dz + 1e-9;
      float rsum_f = p[i].radius + p[j].radius;
      double rsum = static_cast<double>(rsum_f);
      if (d2 < rsum * rsum) {
        double dist = std::sqrt(d2);
        double overlap = (rsum - dist) * 0.5;
        double inv_d = 1.0 / dist;
        float wsum = p[i].inv_mass + p[j].inv_mass;
        double wi = static_cast<double>(p[i].inv_mass / wsum);
        double wj = static_cast<double>(p[j].inv_mass / wsum);
        double corr_x = dx * inv_d * overlap;
        double corr_y = dy * inv_d * overlap;
        double corr_z = dz * inv_d * overlap;
        p[i].px -= corr_x * wi;
        p[i].py -= corr_y * wi;
        p[i].pz -= corr_z * wi;
        p[j].px += corr_x * wj;
        p[j].py += corr_y * wj;
        p[j].pz += corr_z * wj;
      } else if (d2 < 9.0) {
        double rep = 0.000125 / d2;
        p[i].px -= dx * rep;
        p[i].py -= dy * rep;
        p[i].pz -= dz * rep;
        p[j].px += dx * rep;
        p[j].py += dy * rep;
        p[j].pz += dz * rep;
      }
    }
  }

  // Box boundary collisions
  for (size_t i = 0; i < n; ++i) {
    double rad = static_cast<double>(p[i].radius);
    double rest = static_cast<double>(p[i].restitution);
    double lim = static_cast<double>(kBoxHalf) - rad;
    double flo = static_cast<double>(kFloorY) + rad;
    if (p[i].py < flo) {
      double vy = p[i].py - p[i].oy;
      p[i].py = flo;
      p[i].oy = p[i].py + vy * rest;
    }
    if (p[i].px < -lim) { p[i].px = -lim; } else if (p[i].px > lim) { p[i].px = lim; }
    if (p[i].pz < -lim) { p[i].pz = -lim; } else if (p[i].pz > lim) { p[i].pz = lim; }
  }
}

static KernelPassResult run(State& st) {
  st.cur = st.initial;
  for (size_t s = 0; s < kSubsteps; ++s) {
    verlet_step(st.cur.data(), kNumParticles);
  }
  uint64_t h = 14695981039346656037ULL;
  bool ok = true;
  for (size_t i = 0; i < kNumParticles; ++i) {
    if (!std::isfinite(st.cur[i].px) || !std::isfinite(st.cur[i].py) || !std::isfinite(st.cur[i].pz)) {
      ok = false;
    }
    h = fnv1a_step(h, double_bits(st.cur[i].px));
    h = fnv1a_step(h, double_bits(st.cur[i].py));
    h = fnv1a_step(h, double_bits(st.cur[i].pz));
  }
  const uint64_t pairs = (kNumParticles * (kNumParticles - 1) / 2) * kSubsteps;
  return {h, pairs, ok};
}

}  // namespace k_physics

// ---------------------------------------------------------------------------
// Kernel 9: syscall_clock_futex (clock_gettime + pthread_mutex + futex ping-pong)
// ---------------------------------------------------------------------------
namespace k_syscall {

constexpr uint64_t kClockCalls = 20000;
constexpr uint64_t kMutexCalls = 20000;
constexpr uint64_t kFutexPingPongs = 2000;

static KernelPassResult run() {
  uint64_t prev_ns = 0;
  uint64_t non_mono = 0;
  struct timespec ts {};
  for (uint64_t i = 0; i < kClockCalls; ++i) {
    clock_gettime(CLOCK_MONOTONIC, &ts);
    uint64_t cur = static_cast<uint64_t>(ts.tv_sec) * 1000000000ULL + static_cast<uint64_t>(ts.tv_nsec);
    if (cur < prev_ns) ++non_mono;
    prev_ns = cur;
  }

  pthread_mutex_t mtx = PTHREAD_MUTEX_INITIALIZER;
  uint64_t guarded = 0;
  for (uint64_t i = 0; i < kMutexCalls; ++i) {
    pthread_mutex_lock(&mtx);
    guarded += (i & 3) + 1;
    pthread_mutex_unlock(&mtx);
  }
  pthread_mutex_destroy(&mtx);

  // Contended futex ping-pong between 2 threads
  alignas(64) std::atomic<uint32_t> turn {0};
  uint64_t pong_count = 0;
  std::thread peer([&]() {
    for (uint64_t i = 0; i < kFutexPingPongs; ++i) {
      while (turn.load(std::memory_order_acquire) != 1u) {
        syscall(SYS_futex, reinterpret_cast<uint32_t*>(&turn), FUTEX_WAIT_PRIVATE, 0u, nullptr, nullptr, 0);
      }
      ++pong_count;
      turn.store(0u, std::memory_order_release);
      syscall(SYS_futex, reinterpret_cast<uint32_t*>(&turn), FUTEX_WAKE_PRIVATE, 1, nullptr, nullptr, 0);
    }
  });
  for (uint64_t i = 0; i < kFutexPingPongs; ++i) {
    turn.store(1u, std::memory_order_release);
    syscall(SYS_futex, reinterpret_cast<uint32_t*>(&turn), FUTEX_WAKE_PRIVATE, 1, nullptr, nullptr, 0);
    while (turn.load(std::memory_order_acquire) != 0u) {
      syscall(SYS_futex, reinterpret_cast<uint32_t*>(&turn), FUTEX_WAIT_PRIVATE, 1u, nullptr, nullptr, 0);
    }
  }
  peer.join();

  const bool ok = (non_mono == 0) && (pong_count == kFutexPingPongs) && (guarded == kMutexCalls * 5ULL / 2ULL);
  uint64_t h = fnv1a_step(14695981039346656037ULL, guarded);
  h = fnv1a_step(h, pong_count);
  h = fnv1a_step(h, non_mono);
  return {h, kClockCalls + kMutexCalls + kFutexPingPongs * 2ULL, ok};
}

}  // namespace k_syscall

// ---------------------------------------------------------------------------
// Compatibility checks (fork-isolated for faulting / SMC tests)
// ---------------------------------------------------------------------------
namespace compat {

struct ChildOutcome {
  int32_t passed;
  int32_t code;
  uint64_t val1;
  uint64_t val2;
  char msg[128];
};

static void copy_msg(char dst[128], const char* src) {
  size_t i = 0;
  while (src[i] != '\0' && i < 127) {
    dst[i] = src[i];
    ++i;
  }
  dst[i] = '\0';
}

static CompatReport run_forked(const char* name, void (*child_fn)(ChildOutcome*)) {
  int pipefd[2] = {-1, -1};
  if (pipe(pipefd) != 0) {
    return {name, false, "pipe() failed"};
  }
  pid_t pid = fork();
  if (pid < 0) {
    close(pipefd[0]);
    close(pipefd[1]);
    return {name, false, "fork() failed"};
  }
  if (pid == 0) {
    close(pipefd[0]);
    alarm(6);
    ChildOutcome out {};
    child_fn(&out);
    ssize_t w = write(pipefd[1], &out, sizeof(out));
    (void)w;
    close(pipefd[1]);
    _exit(out.passed ? 0 : 1);
  }

  close(pipefd[1]);
  ChildOutcome out {};
  size_t got = 0;
  while (got < sizeof(out)) {
    ssize_t r = read(pipefd[0], reinterpret_cast<char*>(&out) + got, sizeof(out) - got);
    if (r < 0 && errno == EINTR) continue;
    if (r <= 0) break;
    got += static_cast<size_t>(r);
  }
  close(pipefd[0]);

  int status = 0;
  while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {
  }

  if (WIFSIGNALED(status)) {
    char buf[128];
    std::snprintf(buf, sizeof(buf), "child crashed with signal %d", WTERMSIG(status));
    return {name, false, buf};
  }
  if (got < sizeof(out)) {
    char buf[128];
    std::snprintf(buf, sizeof(buf), "child exited (%d) without result", WEXITSTATUS(status));
    return {name, false, buf};
  }
  out.msg[127] = '\0';
  return {name, out.passed != 0, out.msg};
}

// 1. simd_null_sigsegv_recovery: LDR Q0/S0, [PROT_NONE] caught by sigaction(SIGSEGV)
static sigjmp_buf g_segv_jmp;
static volatile uintptr_t g_fault_addr = 0;
static volatile int g_fault_sig = 0;

static void segv_handler(int sig, siginfo_t* info, void* /*ucontext*/) {
  g_fault_sig = sig;
  g_fault_addr = info ? reinterpret_cast<uintptr_t>(info->si_addr) : 0;
  siglongjmp(g_segv_jmp, 1);
}

__attribute__((noinline))
static uint64_t fault_load_q0(const void* addr) {
  uint64_t out = 0;
#if defined(__aarch64__)
  asm volatile(
      "ldr q0, [%1]\n\t"
      "umov %0, v0.d[0]\n\t"
      : "=r"(out)
      : "r"(addr)
      : "v0", "memory");
#elif defined(__x86_64__)
  asm volatile(
      "movdqu (%1), %%xmm0\n\t"
      "movq %%xmm0, %0\n\t"
      : "=r"(out)
      : "r"(addr)
      : "xmm0", "memory");
#else
  out = *reinterpret_cast<const volatile uint64_t*>(addr);
#endif
  return out;
}

__attribute__((noinline))
static uint32_t fault_load_s0(const void* addr) {
  uint32_t out = 0;
#if defined(__aarch64__)
  asm volatile(
      "ldr s0, [%1]\n\t"
      "fmov %w0, s0\n\t"
      : "=r"(out)
      : "r"(addr)
      : "v0", "memory");
#elif defined(__x86_64__)
  asm volatile(
      "movss (%1), %%xmm0\n\t"
      "movd %%xmm0, %0\n\t"
      : "=r"(out)
      : "r"(addr)
      : "xmm0", "memory");
#else
  out = *reinterpret_cast<const volatile uint32_t*>(addr);
#endif
  return out;
}

static void child_simd_null_q0(ChildOutcome* out) {
  void* page = mmap(nullptr, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (page == MAP_FAILED) {
    copy_msg(out->msg, "mmap PROT_NONE failed");
    return;
  }
  struct sigaction sa {};
  sa.sa_sigaction = segv_handler;
  sa.sa_flags = SA_SIGINFO | SA_NODEFER;
  sigemptyset(&sa.sa_mask);
  if (sigaction(SIGSEGV, &sa, nullptr) != 0) {
    copy_msg(out->msg, "sigaction(SIGSEGV) failed");
    munmap(page, 4096);
    return;
  }

  const uintptr_t paddr = reinterpret_cast<uintptr_t>(page);
  bool q_ok = false;
  g_fault_sig = 0;
  g_fault_addr = 0;
  if (sigsetjmp(g_segv_jmp, 1) == 0) {
    volatile uint64_t v = fault_load_q0(page);
    (void)v;
  } else {
    q_ok = (g_fault_sig == SIGSEGV) && (g_fault_addr >= paddr && g_fault_addr < paddr + 4096);
  }
  munmap(page, 4096);
  out->passed = q_ok ? 1 : 0;
  copy_msg(out->msg, q_ok ? "ok" : "no-recovery-or-bad-si_addr");
}

static void child_simd_null_s0(ChildOutcome* out) {
  void* page = mmap(nullptr, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (page == MAP_FAILED) {
    copy_msg(out->msg, "mmap PROT_NONE failed");
    return;
  }
  struct sigaction sa {};
  sa.sa_sigaction = segv_handler;
  sa.sa_flags = SA_SIGINFO | SA_NODEFER;
  sigemptyset(&sa.sa_mask);
  if (sigaction(SIGSEGV, &sa, nullptr) != 0) {
    copy_msg(out->msg, "sigaction(SIGSEGV) failed");
    munmap(page, 4096);
    return;
  }

  const uintptr_t paddr = reinterpret_cast<uintptr_t>(page);
  bool s_ok = false;
  g_fault_sig = 0;
  g_fault_addr = 0;
  void* saddr = reinterpret_cast<char*>(page) + 64;
  if (sigsetjmp(g_segv_jmp, 1) == 0) {
    volatile uint32_t v = fault_load_s0(saddr);
    (void)v;
  } else {
    s_ok = (g_fault_sig == SIGSEGV) && (g_fault_addr >= paddr && g_fault_addr < paddr + 4096);
  }
  munmap(page, 4096);
  out->passed = s_ok ? 1 : 0;
  copy_msg(out->msg, s_ok ? "ok" : "no-recovery-or-bad-si_addr");
}

static CompatReport check_simd_null_sigsegv_recovery() {
  CompatReport q = run_forked("simd_null_q0", child_simd_null_q0);
  CompatReport s = run_forked("simd_null_s0", child_simd_null_s0);
  bool ok = q.passed && s.passed;
  std::string detail = std::string("q0=") + (q.passed ? "PASS" : "FAIL(" + q.detail + ")") +
                       " s0=" + (s.passed ? "PASS" : "FAIL(" + s.detail + ")");
  return {"simd_null_sigsegv_recovery", ok, detail};
}

// 2. ldxp_readonly_page: inline asm ldxp/ldaxp on PROT_READ page
static void child_ldxp_readonly(ChildOutcome* out) {
  void* page = mmap(nullptr, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (page == MAP_FAILED) {
    copy_msg(out->msg, "mmap failed");
    return;
  }
  auto* words = static_cast<uint64_t*>(page);
  constexpr uint64_t kLo = 0x1122334455667788ULL;
  constexpr uint64_t kHi = 0x99AABBCCDDEEFF00ULL;
  words[0] = kLo;
  words[1] = kHi;
  if (mprotect(page, 4096, PROT_READ) != 0) {
    copy_msg(out->msg, "mprotect(PROT_READ) failed");
    munmap(page, 4096);
    return;
  }

  struct sigaction sa {};
  sa.sa_sigaction = segv_handler;
  sa.sa_flags = SA_SIGINFO;
  sigemptyset(&sa.sa_mask);
  sigaction(SIGSEGV, &sa, nullptr);

  if (sigsetjmp(g_segv_jmp, 1) != 0) {
    munmap(page, 4096);
    out->passed = 0;
    copy_msg(out->msg, "SIGSEGV faulting on PROT_READ ldxp/ldaxp");
    return;
  }

  uint64_t lo1 = 0, hi1 = 0, lo2 = 0, hi2 = 0;
#if defined(__aarch64__)
  asm volatile(
      "ldxp %0, %1, [%2]\n\t"
      "clrex\n\t"
      : "=&r"(lo1), "=&r"(hi1)
      : "r"(words)
      : "memory");
  asm volatile(
      "ldaxp %0, %1, [%2]\n\t"
      "clrex\n\t"
      : "=&r"(lo2), "=&r"(hi2)
      : "r"(words)
      : "memory");
#else
  lo1 = lo2 = words[0];
  hi1 = hi2 = words[1];
#endif
  munmap(page, 4096);
  bool ok = (lo1 == kLo && hi1 == kHi && lo2 == kLo && hi2 == kHi);
  out->passed = ok ? 1 : 0;
#if defined(__aarch64__)
  copy_msg(out->msg, ok ? "ldxp+ldaxp succeeded on PROT_READ page" : "ldxp/ldaxp value mismatch");
#else
  copy_msg(out->msg, ok ? "x86_64 native PROT_READ 128-bit read ok" : "read value mismatch");
#endif
}

// 3. fpsr_exception_flags: fetestexcept(FE_DIVBYZERO | FE_INEXACT) across function call
__attribute__((noinline))
static double trigger_fp_exceptions(double a_in, double b_in, double c_in) {
  volatile double a = a_in;
  volatile double b = b_in;
  volatile double c = c_in;
  volatile double r1 = a / b;  // 1.0 / 0.0 -> FE_DIVBYZERO
  volatile double r2 = a / c;  // 1.0 / 3.0 -> FE_INEXACT
  return r1 + r2;
}

static CompatReport check_fpsr_exception_flags() {
  feclearexcept(FE_ALL_EXCEPT);
  int before = fetestexcept(FE_DIVBYZERO | FE_INEXACT);
  volatile double sink = trigger_fp_exceptions(1.0, 0.0, 3.0);
  do_not_optimize(sink);
  int after = fetestexcept(FE_DIVBYZERO | FE_INEXACT);
  feclearexcept(FE_ALL_EXCEPT);
  int cleared = fetestexcept(FE_DIVBYZERO | FE_INEXACT);

  bool has_divz = (after & FE_DIVBYZERO) != 0;
  bool has_inex = (after & FE_INEXACT) != 0;
  bool ok = (before == 0) && has_divz && has_inex && (cleared == 0);
  char buf[160];
  std::snprintf(buf, sizeof(buf), "before=0x%x after=0x%x (div0=%d inexact=%d) cleared=0x%x",
                before, after, has_divz ? 1 : 0, has_inex ? 1 : 0, cleared);
  return {"fpsr_exception_flags", ok, buf};
}

// 4. fpcr_rounding_modes: fesetround(TOWARDZERO / UPWARD / DOWNWARD / TONEAREST)
__attribute__((noinline))
static double add_tiny(double a_in, double b_in) {
  volatile double a = a_in;
  volatile double b = b_in;
  return a + b;
}

__attribute__((noinline))
static double rint_val(double x_in) {
  volatile double x = x_in;
  return std::rint(x);
}

static CompatReport check_fpcr_rounding_modes() {
  int saved = fegetround();
  constexpr double kOne = 1.0;
  constexpr double kTiny = 1e-17;  // smaller than 0.5 ULP at 1.0

  bool ok_up = false, ok_dn = false, ok_tz = false, ok_tn = false;

  if (fesetround(FE_UPWARD) == 0 && fegetround() == FE_UPWARD) {
    double pos = add_tiny(kOne, kTiny);
    double neg = add_tiny(-kOne, -kTiny);
    ok_up = (pos > 1.0) && (neg == -1.0) && (rint_val(2.1) == 3.0) && (rint_val(-2.9) == -2.0);
  }
  if (fesetround(FE_DOWNWARD) == 0 && fegetround() == FE_DOWNWARD) {
    double pos = add_tiny(kOne, kTiny);
    double neg = add_tiny(-kOne, -kTiny);
    ok_dn = (pos == 1.0) && (neg < -1.0) && (rint_val(2.9) == 2.0) && (rint_val(-2.1) == -3.0);
  }
  if (fesetround(FE_TOWARDZERO) == 0 && fegetround() == FE_TOWARDZERO) {
    double pos = add_tiny(kOne, kTiny);
    double neg = add_tiny(-kOne, -kTiny);
    ok_tz = (pos == 1.0) && (neg == -1.0) && (rint_val(2.9) == 2.0) && (rint_val(-2.9) == -2.0);
  }
  if (fesetround(FE_TONEAREST) == 0 && fegetround() == FE_TONEAREST) {
    double pos = add_tiny(kOne, kTiny);
    ok_tn = (pos == 1.0) && (rint_val(2.5) == 2.0) && (rint_val(3.5) == 4.0);
  }
  fesetround(saved >= 0 ? saved : FE_TONEAREST);

  bool ok = ok_up && ok_dn && ok_tz && ok_tn;
  char buf[128];
  std::snprintf(buf, sizeof(buf), "up=%d down=%d zero=%d nearest=%d",
                ok_up ? 1 : 0, ok_dn ? 1 : 0, ok_tz ? 1 : 0, ok_tn ? 1 : 0);
  return {"fpcr_rounding_modes", ok, buf};
}

// 5. futex_upper16_eagain: syscall(SYS_futex, &w, FUTEX_WAIT, 1, &ts) with w=0x00010001 -> -1 / EAGAIN
static CompatReport check_futex_upper16_eagain() {
  uint32_t w = 0x00010001u;
  struct timespec ts {};
  ts.tv_sec = 0;
  ts.tv_nsec = 50 * 1000 * 1000;  // 50 ms safety cap
  errno = 0;
  long rc1 = syscall(SYS_futex, &w, FUTEX_WAIT, 1u, &ts, nullptr, 0);
  int err1 = errno;

  errno = 0;
  long rc2 = syscall(SYS_futex, &w, FUTEX_WAIT_PRIVATE, 1u, &ts, nullptr, 0);
  int err2 = errno;

  bool ok = (rc1 == -1 && err1 == EAGAIN) && (rc2 == -1 && err2 == EAGAIN);
  char buf[128];
  std::snprintf(buf, sizeof(buf), "wait=(rc=%ld,errno=%d) private=(rc=%ld,errno=%d) EAGAIN=%d",
                rc1, err1, rc2, err2, EAGAIN);
  return {"futex_upper16_eagain", ok, buf};
}

// 6. mt_atomic_integrity: 4 threads exact sum check
static CompatReport check_mt_atomic_integrity() {
  constexpr int kThreads = 4;
  constexpr uint64_t kPerThread = 200000;
  alignas(64) std::atomic<uint64_t> sum_add {0};
  alignas(64) std::atomic<uint32_t> sum_cas {0};
  std::vector<std::thread> ths;
  ths.reserve(kThreads);
  for (int t = 0; t < kThreads; ++t) {
    ths.emplace_back([&]() {
      for (uint64_t i = 0; i < kPerThread; ++i) {
        sum_add.fetch_add(1, std::memory_order_acq_rel);
        uint32_t old = sum_cas.load(std::memory_order_relaxed);
        while (!sum_cas.compare_exchange_weak(old, old + 1,
                                              std::memory_order_acq_rel,
                                              std::memory_order_relaxed)) {
        }
      }
    });
  }
  for (auto& th : ths) th.join();
  const uint64_t expect = kThreads * kPerThread;
  const uint64_t got_add = sum_add.load();
  const uint32_t got_cas = sum_cas.load();
  bool ok = (got_add == expect) && (got_cas == expect);
  char buf[128];
  std::snprintf(buf, sizeof(buf), "add=%llu/%llu cas=%u/%llu",
                static_cast<unsigned long long>(got_add),
                static_cast<unsigned long long>(expect),
                got_cas,
                static_cast<unsigned long long>(expect));
  return {"mt_atomic_integrity", ok, buf};
}

// 7. smc_ic_ivau: JIT-like mmap(RWX) + __builtin___clear_cache rewrite test
static void write_ret_imm16(void* code, uint16_t imm) {
#if defined(__aarch64__)
  auto* insns = static_cast<uint32_t*>(code);
  insns[0] = 0x52800000u | (static_cast<uint32_t>(imm) << 5);  // movz w0, #imm
  insns[1] = 0xD65F03C0u;                                      // ret
#elif defined(__x86_64__)
  auto* b = static_cast<uint8_t*>(code);
  b[0] = 0xB8;  // mov eax, imm32
  b[1] = static_cast<uint8_t>(imm & 0xFFu);
  b[2] = static_cast<uint8_t>((imm >> 8) & 0xFFu);
  b[3] = 0x00;
  b[4] = 0x00;
  b[5] = 0xC3;  // ret
#else
  (void)code;
  (void)imm;
#endif
}

static void child_smc_ic_ivau(ChildOutcome* out) {
  void* mem = mmap(nullptr, 4096, PROT_READ | PROT_WRITE | PROT_EXEC,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (mem == MAP_FAILED) {
    copy_msg(out->msg, "mmap(RWX) failed");
    return;
  }
  using Fn = uint32_t (*)();
  auto fn = reinterpret_cast<Fn>(mem);
  char* cmem = static_cast<char*>(mem);

  write_ret_imm16(mem, 0x1234u);
  __builtin___clear_cache(cmem, cmem + 64);
  uint32_t r1 = fn();

  write_ret_imm16(mem, 0x5678u);
  __builtin___clear_cache(cmem, cmem + 64);
  uint32_t r2 = fn();

  write_ret_imm16(mem, 0x9ABCu);
  __builtin___clear_cache(cmem, cmem + 64);
  uint32_t r3 = fn();

  munmap(mem, 4096);
  bool ok = (r1 == 0x1234u && r2 == 0x5678u && r3 == 0x9ABCu);
  out->passed = ok ? 1 : 0;
  std::snprintf(out->msg, sizeof(out->msg), "r1=0x%x r2=0x%x r3=0x%x (expect 0x1234/0x5678/0x9abc)",
                r1, r2, r3);
}

static std::vector<CompatReport> run_all() {
  std::vector<CompatReport> out;
  out.push_back(check_simd_null_sigsegv_recovery());
  out.push_back(run_forked("ldxp_readonly_page", child_ldxp_readonly));
  out.push_back(check_fpsr_exception_flags());
  out.push_back(check_fpcr_rounding_modes());
  out.push_back(check_futex_upper16_eagain());
  out.push_back(check_mt_atomic_integrity());
  out.push_back(run_forked("smc_ic_ivau", child_smc_ic_ivau));
  return out;
}

}  // namespace compat

// ---------------------------------------------------------------------------
// Benchmark harness & JSON formatting
// ---------------------------------------------------------------------------
template <typename Fn>
static KernelBenchReport measure_kernel(const char* name, int warmup, int iters, Fn&& fn) {
  KernelBenchReport rep;
  rep.name = name;

  uint64_t t0 = now_ns();
  KernelPassResult first = fn();
  double first_ms = static_cast<double>(now_ns() - t0) / 1e6;
  rep.first_pass_ms = first_ms;
  rep.checksum = first.checksum;
  rep.ops = first.ops;
  rep.sanity_ok = first.sanity_ok;

  for (int w = 1; w < warmup; ++w) {
    KernelPassResult wr = fn();
    if (wr.checksum != rep.checksum || !wr.sanity_ok) {
      rep.sanity_ok = false;
    }
  }

  std::vector<double> times;
  times.reserve(static_cast<size_t>(iters));
  for (int i = 0; i < iters; ++i) {
    uint64_t s = now_ns();
    KernelPassResult r = fn();
    double ms = static_cast<double>(now_ns() - s) / 1e6;
    times.push_back(ms);
    if (r.checksum != rep.checksum || !r.sanity_ok) {
      rep.sanity_ok = false;
    }
  }

  std::sort(times.begin(), times.end());
  rep.min_ms = times.front();
  rep.max_ms = times.back();
  rep.median_ms = times[times.size() / 2];
  rep.mean_ms = std::accumulate(times.begin(), times.end(), 0.0) / static_cast<double>(times.size());
  rep.ops_per_sec = (rep.median_ms > 0.0) ? (static_cast<double>(rep.ops) / (rep.median_ms / 1000.0)) : 0.0;

  log_line("KERNEL %-20s median=%8.2f ms (first=%8.2f min=%8.2f max=%8.2f) ops/s=%12.0f chk=0x%016llx ok=%d",
           name, rep.median_ms, rep.first_pass_ms, rep.min_ms, rep.max_ms, rep.ops_per_sec,
           static_cast<unsigned long long>(rep.checksum), rep.sanity_ok ? 1 : 0);
  return rep;
}

static std::string json_escape(const std::string& s) {
  std::string out;
  out.reserve(s.size() + 8);
  for (char ch : s) {
    switch (ch) {
      case '"':  out += "\\\""; break;
      case '\\': out += "\\\\"; break;
      case '\n': out += "\\n"; break;
      case '\r': out += "\\r"; break;
      case '\t': out += "\\t"; break;
      default:
        if (static_cast<unsigned char>(ch) < 0x20) {
          char b[8];
          std::snprintf(b, sizeof(b), "\\u%04x", static_cast<unsigned char>(ch));
          out += b;
        } else {
          out.push_back(ch);
        }
        break;
    }
  }
  return out;
}

static std::string hex64(uint64_t v) {
  char buf[32];
  std::snprintf(buf, sizeof(buf), "0x%016llx", static_cast<unsigned long long>(v));
  return buf;
}

static const char* current_arch() {
#if defined(__aarch64__)
  return "arm64-v8a";
#elif defined(__x86_64__)
  return "x86_64";
#else
  return "unknown";
#endif
}

static bool write_text_file(const std::string& path, const std::string& content) {
  if (path.empty()) return false;
  std::ofstream ofs(path, std::ios::binary | std::ios::trunc);
  if (!ofs.is_open()) return false;
  ofs.write(content.data(), static_cast<std::streamsize>(content.size()));
  ofs.flush();
  return ofs.good();
}

static std::string run_full_suite(const std::string& primary_out_path,
                                  int iters,
                                  int warmup,
                                  const std::string& kernel_filter,
                                  bool run_kernels,
                                  bool run_compat) {
  if (iters < 1) iters = 1;
  if (warmup < 1) warmup = 1;

  log_line("TETO_BENCH_START arch=%s iters=%d warmup=%d filter=%s",
           current_arch(), iters, warmup, kernel_filter.c_str());

  uint64_t suite_start = now_ns();
  std::vector<KernelBenchReport> kernels;

  auto want = [&](const char* name) {
    return run_kernels && (kernel_filter.empty() || kernel_filter == "all" || kernel_filter == name);
  };

  if (want("mat4_skinning")) {
    k_skinning::State st;
    kernels.push_back(measure_kernel("mat4_skinning", warmup, iters, [&]() { return k_skinning::run(st); }));
  }
  if (want("bvh_raycast")) {
    k_bvh::State st;
    kernels.push_back(measure_kernel("bvh_raycast", warmup, iters, [&]() { return k_bvh::run(st); }));
  }
  if (want("il2cpp_vtable")) {
    k_vtable::State st;
    kernels.push_back(measure_kernel("il2cpp_vtable", warmup, iters, [&]() { return k_vtable::run(st); }));
  }
  if (want("struct_tree_walk")) {
    k_tree::State st;
    kernels.push_back(measure_kernel("struct_tree_walk", warmup, iters, [&]() { return k_tree::run(st); }));
  }
  if (want("short_loops_mix")) {
    k_short_loops::State st;
    kernels.push_back(measure_kernel("short_loops_mix", warmup, iters, [&]() { return k_short_loops::run(st); }));
  }
  if (want("mt_atomics_4t")) {
    kernels.push_back(measure_kernel("mt_atomics_4t", warmup, iters, []() { return k_mt_atomics::run(); }));
  }
  if (want("crypto_sha256_crc")) {
    k_crypto::State st;
    kernels.push_back(measure_kernel("crypto_sha256_crc", warmup, iters, [&]() { return k_crypto::run(st); }));
  }
  if (want("physics_verlet_fp")) {
    k_physics::State st;
    kernels.push_back(measure_kernel("physics_verlet_fp", warmup, iters, [&]() { return k_physics::run(st); }));
  }
  if (want("syscall_clock_futex")) {
    kernels.push_back(measure_kernel("syscall_clock_futex", warmup, iters, []() { return k_syscall::run(); }));
  }

  std::vector<CompatReport> compats;
  int compat_passed = 0;
  if (run_compat) {
    compats = compat::run_all();
    for (const auto& c : compats) {
      if (c.passed) ++compat_passed;
      log_line("COMPAT %-28s %s (%s)", c.name.c_str(), c.passed ? "PASS" : "FAIL", c.detail.c_str());
    }
  }

  double total_ms = static_cast<double>(now_ns() - suite_start) / 1e6;

  std::ostringstream js;
  js << std::fixed << std::setprecision(4);
  js << "{\n";
  js << "  \"suite_version\": " << kSuiteVersion << ",\n";
  js << "  \"arch\": \"" << current_arch() << "\",\n";
  js << "  \"compiler\": \"" << json_escape(__VERSION__) << "\",\n";
  js << "  \"iters\": " << iters << ",\n";
  js << "  \"warmup\": " << warmup << ",\n";
  js << "  \"total_bench_ms\": " << total_ms << ",\n";
  js << "  \"kernels\": {\n";
  for (size_t i = 0; i < kernels.size(); ++i) {
    const auto& k = kernels[i];
    js << "    \"" << k.name << "\": {\n";
    js << "      \"first_pass_ms\": " << k.first_pass_ms << ",\n";
    js << "      \"median_ms\": " << k.median_ms << ",\n";
    js << "      \"min_ms\": " << k.min_ms << ",\n";
    js << "      \"mean_ms\": " << k.mean_ms << ",\n";
    js << "      \"max_ms\": " << k.max_ms << ",\n";
    js << "      \"ops\": " << k.ops << ",\n";
    js << "      \"ops_per_sec\": " << std::setprecision(2) << k.ops_per_sec << std::setprecision(4) << ",\n";
    js << "      \"checksum\": \"" << hex64(k.checksum) << "\",\n";
    js << "      \"sanity_ok\": " << (k.sanity_ok ? "true" : "false") << "\n";
    js << "    }" << (i + 1 < kernels.size() ? "," : "") << "\n";
  }
  js << "  },\n";
  js << "  \"compat\": {\n";
  for (size_t i = 0; i < compats.size(); ++i) {
    const auto& c = compats[i];
    js << "    \"" << c.name << "\": {\n";
    js << "      \"passed\": " << (c.passed ? "true" : "false") << ",\n";
    js << "      \"detail\": \"" << json_escape(c.detail) << "\"\n";
    js << "    }" << (i + 1 < compats.size() ? "," : "") << "\n";
  }
  js << "  },\n";
  js << "  \"compat_passed\": " << compat_passed << ",\n";
  js << "  \"compat_total\": " << compats.size() << "\n";
  js << "}\n";

  const std::string json_str = js.str();
  bool wrote_primary = write_text_file(primary_out_path, json_str);
  bool wrote_default = false;
  if (primary_out_path != kDefaultOutPath) {
    wrote_default = write_text_file(kDefaultOutPath, json_str);
  } else {
    wrote_default = wrote_primary;
  }

  log_line("TETO_BENCH_SAVED primary=%s(%d) default=%s(%d)",
           primary_out_path.c_str(), wrote_primary ? 1 : 0,
           kDefaultOutPath, wrote_default ? 1 : 0);
  log_line("TETO_BENCH_DONE arch=%s kernels=%zu compat=%d/%zu total_ms=%.2f",
           current_arch(), kernels.size(), compat_passed, compats.size(), total_ms);
  return json_str;
}

}  // namespace teto_bench

#if defined(TETO_BENCH_STANDALONE_MAIN)

int main(int argc, char** argv) {
  int iters = 5;
  int warmup = 1;
  std::string out_path = teto_bench::kDefaultOutPath;
  std::string filter = "all";
  bool run_kernels = true;
  bool run_compat = true;

  for (int i = 1; i < argc; ++i) {
    std::string arg = argv[i];
    if (arg == "--iters" && i + 1 < argc) {
      iters = std::atoi(argv[++i]);
    } else if (arg == "--warmup" && i + 1 < argc) {
      warmup = std::atoi(argv[++i]);
    } else if (arg == "--out" && i + 1 < argc) {
      out_path = argv[++i];
    } else if (arg == "--kernel" && i + 1 < argc) {
      filter = argv[++i];
    } else if (arg == "--no-compat") {
      run_compat = false;
    } else if (arg == "--only-compat") {
      run_kernels = false;
    }
  }

  teto_bench::run_full_suite(out_path, iters, warmup, filter, run_kernels, run_compat);
  return 0;
}

#else

extern "C" JNIEXPORT jstring JNICALL
Java_com_qemuplay_tetobench_BenchActivity_runSuite(JNIEnv* env,
                                                   jobject /*thiz*/,
                                                   jstring j_out_path,
                                                   jint j_iters) {
  std::string out_path = teto_bench::kDefaultOutPath;
  if (j_out_path != nullptr) {
    const char* chars = env->GetStringUTFChars(j_out_path, nullptr);
    if (chars != nullptr) {
      if (chars[0] != '\0') out_path = chars;
      env->ReleaseStringUTFChars(j_out_path, chars);
    }
  }
  int iters = (j_iters > 0) ? static_cast<int>(j_iters) : 5;
  std::string json = teto_bench::run_full_suite(out_path, iters, 1, "all", true, true);
  return env->NewStringUTF(json.c_str());
}

#endif
