// harc_thread_rt.h — Coroutine runtime for HARC test simulation.
//
// Slim port of arch-com's `arch_thread_rt.h`. The two runtimes are
// independent (HARC owns its build artifacts and doesn't link against
// arch's runtime), but the cooperative-scheduler model is identical so
// HARC tests can interoperate with arch DUTs that drop in their own
// thread-sim later without two competing schedulers in one process.
//
// Phase 1 (this file):
//   - Single OS thread, single clock domain.
//   - Each `run` block (and later: each `driver` / `agent` / `monitor`)
//     compiles to a C++20 coroutine returning `HarcThread`.
//   - One `ThreadScheduler` per test instance owns all coroutines.
//   - Awaiters:
//       * `wait_until(slot, pred)`  — suspend; resume on next posedge
//                                      where pred() returns true.
//       * `wait_cycles(slot, N)`    — suspend; resume after N posedges
//                                      (N>=1).
//
// Out of Phase 1 scope: fork/join, resource locks, multi-thread
// scheduling on multiple OS threads, cross-domain clocks. Those land
// in subsequent phases under the same surface so test source doesn't
// shift when the runtime grows up.
//
// Why match arch's runtime structure: HARC is the sister verification
// language. When HARC drivers/monitors bind to ARCH `bus` types they
// will eventually run alongside ARCH-emitted threads in the same
// process. Keeping the two runtimes structurally identical (same slot
// states, same tick-pass semantics) means later merging them into a
// shared runtime is a structural rename, not a semantic redesign.

#pragma once

#include <coroutine>
#include <memory>
#include <unordered_set>
#include <algorithm>
#include <functional>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <initializer_list>
#include <type_traits>
#include <utility>
#include <vector>
#include <atomic>
#include <thread>
#include <array>

// 65–128-bit integer type for whole-signal arithmetic and >64-bit
// hex literals. File-scope (not inside `harc_rt::`) so emitted code
// can reference it bare. Mirrors arch-com's `_arch_u128` (see
// arch-com/src/sim_codegen/mod.rs:767).
typedef unsigned __int128 _harc_u128;

namespace harc_rt {

struct HarcFatalAbort {};

// Fatal cancellation is test-local and shared atomically with actor workers.
struct FatalFlag {
    std::atomic<bool> value{false};
    FatalFlag(bool initial = false) : value(initial) {}
    void operator=(bool v) { value.store(v, std::memory_order_release); }
    operator bool() const { return value.load(std::memory_order_acquire); }
    void check() const { if (*this) throw HarcFatalAbort{}; }
};
inline thread_local const FatalFlag* active_fatal = nullptr;
// Each OS worker installs the same token; nested test scopes restore their
// predecessor so cancellation cannot leak into a later test.
struct FatalScope {
    const FatalFlag* previous;
    explicit FatalScope(const FatalFlag& flag) : previous(active_fatal) { active_fatal = &flag; }
    ~FatalScope() { active_fatal = previous; }
    FatalScope(const FatalScope&) = delete;
};
inline void cancellation_point() { if (active_fatal) active_fatal->check(); }

// ── Wide-vector interop ─────────────────────────────────────────────────────
//
// Verilator lowers SystemVerilog ports by bit-width:
//   1..32 bits   → uint8_t / uint16_t / uint32_t
//   33..64 bits  → uint64_t
//   >64 bits     → VlWide<N>  (array of N uint32_t words, N=ceil(W/32))
//
// HARC's testbench source language doesn't have separate "narrow"/"wide"
// types — every integer expression flows through the same shape. Narrow
// values use native integers / `_harc_u128`; wider vector values use
// `HarcWide<N>`, a small LSB-first 32-bit word array. This is deliberately
// sized by the compiler from the HARC type and supports the language-level
// vector target of up to 1024 bits (N <= 32).
//
// Mirrors arch-com's `_arch_u128` design (see arch-com src/sim_codegen/
// mod.rs:767 for the equivalent typedef and conversion helpers). The
// `_harc_u128` typedef is at file scope above; the helpers below use
// it for the value type so codegen can emit `_harc_u128` literals
// without namespace qualification.

// BEGIN FORMAL WORD KERNELS
// Arithmetic kernels operate on distinct, valid arrays of `count` words.
// Runtime wrappers supply std::array storage; proofs use the same bodies.
inline void harc_word_mask(uint32_t* words, unsigned count, unsigned width) {
    const unsigned total = count * 32;
    if (width >= total) return;
    const unsigned keep_words = width / 32;
    const unsigned keep_bits = width % 32;
    for (unsigned i = keep_words + (keep_bits ? 1 : 0); i < count; ++i) words[i] = 0;
    if (keep_words < count) {
        if (keep_bits == 0) {
            for (unsigned i = keep_words; i < count; ++i) words[i] = 0;
        } else {
            words[keep_words] &= (static_cast<uint32_t>(1) << keep_bits) - 1u;
        }
    }
}

inline void harc_word_sext(uint32_t* words, unsigned count, unsigned source_width, unsigned dest_width) {
    harc_word_mask(words, count, source_width);
    if (source_width == 0 || dest_width == 0) {
        for (unsigned i = 0; i < count; ++i) words[i] = 0;
        return;
    }
    const unsigned sign_bit = source_width - 1;
    const unsigned sign_word = sign_bit / 32;
    const unsigned sign_off = sign_bit % 32;
    const bool neg = sign_word < count && ((words[sign_word] >> sign_off) & 1u);
    if (neg) {
        for (unsigned i = 0; i < count; ++i) {
            const unsigned low = i * 32;
            if (source_width <= low) words[i] = ~static_cast<uint32_t>(0);
            else if (source_width < low + 32)
                words[i] |= ~static_cast<uint32_t>(0) << (source_width - low);
        }
    }
    harc_word_mask(words, count, dest_width);
}

inline void harc_word_add(uint32_t* out, const uint32_t* lhs, const uint32_t* rhs, unsigned count) {
    uint64_t carry = 0;
    for (unsigned i = 0; i < count; ++i) {
        const uint64_t sum = static_cast<uint64_t>(lhs[i]) + rhs[i] + carry;
        out[i] = static_cast<uint32_t>(sum);
        carry = sum >> 32;
    }
}

inline void harc_word_sub(uint32_t* out, const uint32_t* lhs, const uint32_t* rhs, unsigned count) {
    uint64_t borrow = 0;
    for (unsigned i = 0; i < count; ++i) {
        const uint64_t l = lhs[i];
        const uint64_t r = static_cast<uint64_t>(rhs[i]) + borrow;
        out[i] = static_cast<uint32_t>(l - r);
        borrow = l < r ? 1 : 0;
    }
}
// END FORMAL WORD KERNELS

template<std::size_t N>
struct HarcWide {
    std::array<uint32_t, N> words{};

    HarcWide() = default;

    // A negative operand SIGN-extends across every word, not just the
    // low four. Zero-filling above bit 128 made `HarcWide<32>(-1)` the
    // value 2^128-1 rather than the all-ones two's-complement -1, so
    // `w + (0 - 1)` answered 2^128 where 0 was correct — and `w - 1`,
    // the same arithmetic spelled differently, answered correctly.
    // Unsigned and non-negative operands zero-fill exactly as before.
    template<typename T, typename = std::enable_if_t<std::is_integral_v<T> || std::is_enum_v<T>>>
    HarcWide(T v) {
        _harc_u128 u = static_cast<_harc_u128>(v);
        const uint32_t fill = (std::is_signed_v<T> && v < T{0}) ? 0xFFFFFFFFu : 0u;
        for (std::size_t i = 0; i < N; ++i) {
            words[i] = (i < 4) ? static_cast<uint32_t>(u >> (32 * i)) : fill;
        }
    }

    // libstdc++ does not classify its `unsigned __int128` extension as an
    // integral type under every C++20 dialect. Keep the carrier conversion
    // available independently of that implementation-defined type trait.
    HarcWide(_harc_u128 v) {
        for (std::size_t i = 0; i < N; ++i) {
            words[i] = (i < 4) ? static_cast<uint32_t>(v >> (32 * i)) : 0u;
        }
    }

    HarcWide(std::initializer_list<uint32_t> init) {
        std::size_t i = 0;
        for (uint32_t w : init) {
            if (i < N) words[i] = w;
            ++i;
        }
    }

    // Widening conversion between word counts: a value is sized by its own
    // width, its destination slot by the declared width of the local it
    // lands in, and the two legitimately differ (`let b : uint<256> =
    // a.zext<200>()`, or a plain `uint<130>` value assigned into a
    // `uint<256>` local). Copy the source words and zero-fill the rest.
    // Narrowing stays a compile error: dropping words is only correct
    // behind an explicit `harc_wide_trunc`, which masks to a stated width.
    template<std::size_t M, typename = std::enable_if_t<(M < N)>>
    HarcWide(const HarcWide<M>& other) {
        for (std::size_t i = 0; i < M; ++i) words[i] = other.words[i];
    }

    uint32_t operator[](std::size_t i) const { return i < N ? words[i] : 0u; }
    uint32_t& operator[](std::size_t i) { return words[i]; }

    operator uint64_t() const {
        uint64_t v = 0;
        if constexpr (N >= 1) v |= static_cast<uint64_t>(words[0]);
        if constexpr (N >= 2) v |= static_cast<uint64_t>(words[1]) << 32;
        return v;
    }

    operator _harc_u128() const {
        _harc_u128 v = 0;
        if constexpr (N >= 1) v |= static_cast<_harc_u128>(words[0]);
        if constexpr (N >= 2) v |= static_cast<_harc_u128>(words[1]) << 32;
        if constexpr (N >= 3) v |= static_cast<_harc_u128>(words[2]) << 64;
        if constexpr (N >= 4) v |= static_cast<_harc_u128>(words[3]) << 96;
        return v;
    }
};

template<std::size_t N>
inline HarcWide<N> harc_wide_from_binary(const char* bits) {
    HarcWide<N> v;
    if (!bits) return v;
    std::size_t len = 0;
    while (bits[len] != '\0') ++len;
    for (std::size_t src = 0; src < len; ++src) {
        const char ch = bits[len - 1 - src];
        if (ch != '1') continue;
        const std::size_t word = src / 32;
        const std::size_t bit = src % 32;
        if (word < N) v.words[word] |= (uint32_t{1} << bit);
    }
    return v;
}

template<typename T> struct is_harc_wide : std::false_type {};
template<std::size_t N> struct is_harc_wide<HarcWide<N>> : std::true_type {};
template<typename T>
inline constexpr bool is_harc_wide_v = is_harc_wide<std::remove_cv_t<std::remove_reference_t<T>>>::value;
template<typename T> struct harc_wide_words;
template<std::size_t N> struct harc_wide_words<HarcWide<N>> { static constexpr std::size_t value = N; };

// Marker trait for co-sim accessor proxies (harc_cosim_rt.h
// specializes it). Used instead of `is_convertible_v<Sig, uint64_t>`
// in the signal helpers: convertibility is broader than "proxy" —
// HarcWide itself converts to uint64_t, and keying the scalar-read
// path on convertibility would silently truncate a future wide call
// site.
template<typename T> struct harc_is_accessor_proxy : std::false_type {};
template<typename T>
inline constexpr bool harc_is_accessor_proxy_v =
    harc_is_accessor_proxy<std::remove_cv_t<std::remove_reference_t<T>>>::value;


template<typename T>
inline long long harc_printf_ll(const T& v) {
    if constexpr (is_harc_wide_v<T>) {
        return static_cast<long long>(static_cast<uint64_t>(v));
    } else {
        return static_cast<long long>(v);
    }
}

// `%llu` twin of `harc_printf_ll`, for an unsigned value of 64 bits or more
// (the low 64 bits of a wider one, as `harc_printf_ll` prints).
template<typename T>
inline unsigned long long harc_printf_ull(const T& v) {
    return static_cast<unsigned long long>(static_cast<uint64_t>(v));
}

template<std::size_t A, std::size_t B>
inline bool operator==(const HarcWide<A>& lhs, const HarcWide<B>& rhs) {
    constexpr std::size_t M = (A > B) ? A : B;
    for (std::size_t i = 0; i < M; ++i) {
        const uint32_t l = (i < A) ? lhs.words[i] : 0u;
        const uint32_t r = (i < B) ? rhs.words[i] : 0u;
        if (l != r) return false;
    }
    return true;
}

template<std::size_t A, std::size_t B>
inline bool operator!=(const HarcWide<A>& lhs, const HarcWide<B>& rhs) {
    return !(lhs == rhs);
}

template<std::size_t N, typename T, typename = std::enable_if_t<std::is_integral_v<T> || std::is_enum_v<T>>>
inline bool operator==(const HarcWide<N>& lhs, T rhs) {
    return lhs == HarcWide<N>(rhs);
}

template<std::size_t N, typename T, typename = std::enable_if_t<std::is_integral_v<T> || std::is_enum_v<T>>>
inline bool operator==(T lhs, const HarcWide<N>& rhs) {
    return HarcWide<N>(lhs) == rhs;
}

template<std::size_t N, typename T, typename = std::enable_if_t<std::is_integral_v<T> || std::is_enum_v<T>>>
inline bool operator!=(const HarcWide<N>& lhs, T rhs) {
    return !(lhs == rhs);
}

template<std::size_t N, typename T, typename = std::enable_if_t<std::is_integral_v<T> || std::is_enum_v<T>>>
inline bool operator!=(T lhs, const HarcWide<N>& rhs) {
    return !(lhs == rhs);
}

template<std::size_t N>
inline HarcWide<N> harc_wide_mask_bits(HarcWide<N> value, unsigned width) {
    harc_word_mask(value.words.data(), static_cast<unsigned>(N), width);
    return value;
}

// ZERO-extend, whatever the source's sign. The converting constructor
// sign-extends a negative operand (see its comment), which is right for
// `w + (0 - 1)` and wrong for a function named zext: routing this
// through it turned `zext<1024>` of a negative into 2^1024-1 where it
// had been 2^128-1. Neither is the 2^64-1 a 64-bit source should give —
// that needs the source width, which the two-argument overload below
// takes and masks with — but a widening step named "zero-extend" must
// not be the thing that introduces the sign bits.
template<std::size_t N, typename T>
inline HarcWide<N> harc_wide_zext(T value) {
    HarcWide<N> out;
    _harc_u128 u;
    if constexpr (std::is_enum_v<T>) {
        u = static_cast<_harc_u128>(
            static_cast<std::make_unsigned_t<std::underlying_type_t<T>>>(value));
    } else if constexpr (std::is_signed_v<T>) {
        u = static_cast<_harc_u128>(static_cast<std::make_unsigned_t<T>>(value));
    } else {
        u = static_cast<_harc_u128>(value);
    }
    for (std::size_t i = 0; i < N && i < 4; ++i) {
        out.words[i] = static_cast<uint32_t>(u >> (32 * i));
    }
    return out;
}

template<std::size_t N, std::size_t M>
inline HarcWide<N> harc_wide_zext(const HarcWide<M>& value) {
    HarcWide<N> out;
    constexpr std::size_t C = (N < M) ? N : M;
    for (std::size_t i = 0; i < C; ++i) out.words[i] = value.words[i];
    return out;
}

template<std::size_t N, typename T>
inline HarcWide<N> harc_wide_zext(T value, unsigned source_width) {
    return harc_wide_mask_bits(harc_wide_zext<N>(value), source_width);
}

template<std::size_t N, typename T>
inline HarcWide<N> harc_wide_trunc(T value, unsigned width) {
    return harc_wide_mask_bits(HarcWide<N>(value), width);
}

template<std::size_t N, std::size_t M>
inline HarcWide<N> harc_wide_trunc(const HarcWide<M>& value, unsigned width) {
    return harc_wide_mask_bits(harc_wide_zext<N>(value), width);
}

// The starting value is the CONVERTING CONSTRUCTOR, not `harc_wide_zext`.
//
// `source_width` is the width the CALLER declares, and the C++ argument
// is usually narrower than it: a source-level `-1` arrives as a 32-bit
// `int` under `source_width = 64`. `harc_wide_zext` converts a signed T
// through `make_unsigned_t<T>`, so `int(-1)` becomes 0x0000'0000'FFFF'FFFF
// — correct zero-extension of a 32-bit source, but it leaves bit 63
// CLEAR, so the sign probe below reads a negative value as positive and
// skips the extension entirely. `sb.wide = -1` on a `uint<256>` field
// then stored 2^32-1 instead of all-ones, silently.
//
// The constructor sign-extends a signed operand across every word, which
// is exactly the raw two's-complement pattern this function must mask to
// `source_width`. `harc_wide_zext` is still right for its own callers —
// a function named "zero-extend" must not introduce sign bits (that is
// what harc#653 fixed) — but sign-extension cannot be built on top of
// it. The two were the same function until then, which is why splitting
// them moved this bug here.
template<std::size_t N, typename T>
inline HarcWide<N> harc_wide_sext(T value, unsigned source_width, unsigned dest_width) {
    HarcWide<N> out = HarcWide<N>(value);
    harc_word_sext(out.words.data(), static_cast<unsigned>(N), source_width, dest_width);
    return out;
}

template<std::size_t N>
inline bool harc_wide_get_bit(const HarcWide<N>& v, unsigned bit) {
    return bit < N * 32 && ((v.words[bit / 32] >> (bit % 32)) & 1u);
}

template<std::size_t N>
inline void harc_wide_set_bit(HarcWide<N>& v, unsigned bit) {
    if (bit < N * 32) v.words[bit / 32] |= uint32_t{1} << (bit % 32);
}

template<std::size_t N>
inline void harc_wide_clear_bit(HarcWide<N>& v, unsigned bit) {
    if (bit < N * 32) v.words[bit / 32] &= ~(uint32_t{1} << (bit % 32));
}

template<std::size_t N, typename Val>
inline void harc_wide_write_bits(HarcWide<N>& dst, unsigned lo, unsigned width, const Val& value) {
    for (unsigned b = 0; b < width && lo + b < N * 32; ++b) {
        bool bit = false;
        if constexpr (is_harc_wide_v<std::remove_cv_t<std::remove_reference_t<Val>>>) {
            bit = harc_wide_get_bit(value, b);
        } else {
            const _harc_u128 raw = static_cast<_harc_u128>(value);
            bit = b < 128 && ((raw >> b) & 1u);
        }
        if (bit) {
            harc_wide_set_bit(dst, lo + b);
        } else {
            harc_wide_clear_bit(dst, lo + b);
        }
    }
}

// Extract an arbitrary bit range into a width-sized wide carrier. Unlike
// `harc_bits`, this never truncates the result to 64 bits. Bits outside the
// requested range and storage padding in the final word are always zero.
template<std::size_t OutWords, std::size_t InWords>
inline HarcWide<OutWords> harc_wide_extract_bits(
    const HarcWide<InWords>& value, unsigned lo, unsigned width) {
    HarcWide<OutWords> out;
    const unsigned capped = width < OutWords * 32 ? width : OutWords * 32;
    for (unsigned b = 0; b < capped; ++b) {
        if (harc_wide_get_bit(value, lo + b)) harc_wide_set_bit(out, b);
    }
    return harc_wide_mask_bits(out, capped);
}

template<std::size_t OutWords>
inline HarcWide<OutWords> harc_wide_extract_bits(
    _harc_u128 value, unsigned lo, unsigned width) {
    return harc_wide_extract_bits<OutWords>(harc_wide_zext<4>(value), lo, width);
}

template<std::size_t N>
inline HarcWide<N> operator+(const HarcWide<N>& lhs, const HarcWide<N>& rhs) {
    HarcWide<N> out;
    harc_word_add(out.words.data(), lhs.words.data(), rhs.words.data(), static_cast<unsigned>(N));
    return out;
}

template<std::size_t N>
inline HarcWide<N> operator-(const HarcWide<N>& lhs, const HarcWide<N>& rhs) {
    HarcWide<N> out;
    harc_word_sub(out.words.data(), lhs.words.data(), rhs.words.data(), static_cast<unsigned>(N));
    return out;
}

template<std::size_t N>
inline HarcWide<N> operator*(const HarcWide<N>& lhs, const HarcWide<N>& rhs) {
    HarcWide<N> out;
    for (std::size_t i = 0; i < N; ++i) {
        uint64_t carry = 0;
        for (std::size_t j = 0; j + i < N; ++j) {
            const uint64_t cur = static_cast<uint64_t>(out.words[i + j])
                + static_cast<uint64_t>(lhs.words[i]) * rhs.words[j]
                + carry;
            out.words[i + j] = static_cast<uint32_t>(cur);
            carry = cur >> 32;
        }
    }
    return out;
}

template<std::size_t N>
inline HarcWide<N> operator&(const HarcWide<N>& lhs, const HarcWide<N>& rhs) {
    HarcWide<N> out;
    for (std::size_t i = 0; i < N; ++i) out.words[i] = lhs.words[i] & rhs.words[i];
    return out;
}

template<std::size_t N>
inline HarcWide<N> operator|(const HarcWide<N>& lhs, const HarcWide<N>& rhs) {
    HarcWide<N> out;
    for (std::size_t i = 0; i < N; ++i) out.words[i] = lhs.words[i] | rhs.words[i];
    return out;
}

template<std::size_t N>
inline HarcWide<N> operator^(const HarcWide<N>& lhs, const HarcWide<N>& rhs) {
    HarcWide<N> out;
    for (std::size_t i = 0; i < N; ++i) out.words[i] = lhs.words[i] ^ rhs.words[i];
    return out;
}

template<std::size_t N>
inline HarcWide<N> operator~(const HarcWide<N>& value) {
    HarcWide<N> out;
    for (std::size_t i = 0; i < N; ++i) out.words[i] = ~value.words[i];
    return out;
}

template<std::size_t N, typename S, typename = std::enable_if_t<std::is_integral_v<S>>>
inline HarcWide<N> operator<<(const HarcWide<N>& value, S shift_raw) {
    HarcWide<N> out;
    if constexpr (std::is_signed_v<S>) {
        if (shift_raw < 0) return out;
    }
    if (static_cast<_harc_u128>(shift_raw) >= N * 32) return out;
    const unsigned shift = static_cast<unsigned>(shift_raw);
    const unsigned word_shift = shift / 32;
    const unsigned bit_shift = shift % 32;
    for (std::size_t i = word_shift; i < N; ++i) {
        uint64_t part = static_cast<uint64_t>(value.words[i - word_shift]) << bit_shift;
        out.words[i] |= static_cast<uint32_t>(part);
        if (bit_shift && i + 1 < N) out.words[i + 1] |= static_cast<uint32_t>(part >> 32);
    }
    return out;
}

template<std::size_t N, typename S, typename = std::enable_if_t<std::is_integral_v<S>>>
inline HarcWide<N> operator>>(const HarcWide<N>& value, S shift_raw) {
    HarcWide<N> out;
    if constexpr (std::is_signed_v<S>) {
        if (shift_raw < 0) return out;
    }
    if (static_cast<_harc_u128>(shift_raw) >= N * 32) return out;
    const unsigned shift = static_cast<unsigned>(shift_raw);
    const unsigned word_shift = shift / 32;
    const unsigned bit_shift = shift % 32;
    for (std::size_t i = 0; i + word_shift < N; ++i) {
        uint64_t part = value.words[i + word_shift];
        if (bit_shift && i + word_shift + 1 < N) part |= static_cast<uint64_t>(value.words[i + word_shift + 1]) << 32;
        out.words[i] = static_cast<uint32_t>(part >> bit_shift);
    }
    return out;
}

template<std::size_t N>
inline bool operator<(const HarcWide<N>& lhs, const HarcWide<N>& rhs) {
    for (std::size_t i = N; i > 0; --i) {
        if (lhs.words[i - 1] != rhs.words[i - 1]) return lhs.words[i - 1] < rhs.words[i - 1];
    }
    return false;
}

template<std::size_t N>
inline bool operator>(const HarcWide<N>& lhs, const HarcWide<N>& rhs) { return rhs < lhs; }

template<std::size_t N>
inline bool operator<=(const HarcWide<N>& lhs, const HarcWide<N>& rhs) { return !(rhs < lhs); }

template<std::size_t N>
inline bool operator>=(const HarcWide<N>& lhs, const HarcWide<N>& rhs) { return !(lhs < rhs); }

template<std::size_t N>
inline bool harc_wide_is_zero(const HarcWide<N>& value) {
    for (uint32_t word : value.words) if (word != 0) return false;
    return true;
}

inline uint64_t harc_u64_shift_count(uint64_t value, uint64_t limit) {
    return value >= limit ? limit : value;
}

inline uint64_t harc_u128_shift_count(_harc_u128 value, uint64_t limit) {
    if ((value >> 64) != 0) return limit;
    return harc_u64_shift_count(static_cast<uint64_t>(value), limit);
}

template<std::size_t N>
inline uint64_t harc_wide_shift_count(const HarcWide<N>& value, uint64_t limit) {
    for (std::size_t i = 2; i < N; ++i) {
        if (value.words[i] != 0) return limit;
    }
    uint64_t low = value.words[0];
    if constexpr (N > 1) low |= static_cast<uint64_t>(value.words[1]) << 32;
    return harc_u64_shift_count(low, limit);
}

template<std::size_t N>
inline bool harc_wide_slt(HarcWide<N> lhs, HarcWide<N> rhs, unsigned width) {
    lhs = harc_wide_mask_bits(lhs, width);
    rhs = harc_wide_mask_bits(rhs, width);
    if (width == 0) return false;
    const bool lhs_negative = harc_wide_get_bit(lhs, width - 1);
    const bool rhs_negative = harc_wide_get_bit(rhs, width - 1);
    if (lhs_negative != rhs_negative) return lhs_negative;
    return lhs < rhs;
}

template<std::size_t N>
inline HarcWide<N> harc_wide_divmod(const HarcWide<N>& lhs, const HarcWide<N>& rhs, HarcWide<N>* rem_out) {
    HarcWide<N> q;
    HarcWide<N> r;
    if (harc_wide_is_zero(rhs)) {
        if (rem_out) *rem_out = lhs;
        return q;
    }
    for (unsigned bit = static_cast<unsigned>(N * 32); bit > 0; --bit) {
        r = r << 1;
        if (harc_wide_get_bit(lhs, bit - 1)) r.words[0] |= 1u;
        if (r >= rhs) {
            r = r - rhs;
            harc_wide_set_bit(q, bit - 1);
        }
    }
    if (rem_out) *rem_out = r;
    return q;
}

template<std::size_t N>
inline HarcWide<N> operator/(const HarcWide<N>& lhs, const HarcWide<N>& rhs) {
    return harc_wide_divmod(lhs, rhs, static_cast<HarcWide<N>*>(nullptr));
}

template<std::size_t N>
inline HarcWide<N> operator%(const HarcWide<N>& lhs, const HarcWide<N>& rhs) {
    HarcWide<N> r;
    (void)harc_wide_divmod(lhs, rhs, &r);
    return r;
}

// Mixed operands: `HarcWide<N>` with an INTEGER.
//
// `HarcWide<N>` converts implicitly to BOTH `uint64_t` and
// `_harc_u128`, so `w + 1` names two equally good built-in additions
// and g++ rejects it: "ambiguous overload for `operator+` (operand
// types are `harc_rt::HarcWide<32>` and `int`)". Both backends emitted
// that for any scalar past 128 bits — lowered programs nobody could
// build. `operator==`/`operator!=` above already state the rule, and
// `harc_wide_negate` writes it out by hand as `(~value) +
// HarcWide<N>(1)`: widen the integer to the wide operand's width and
// use the homogeneous operator.
//
// ONLY the sign-agnostic operators are defined, and only for two
// operands of the SAME width. `+`, `-`, `*`, `&`, `|` and `^` give the
// same N-word answer whether their operands are read as signed or
// unsigned, so one implementation is correct for both. Two rules
// follow, and both were learned by getting them wrong:
//
//   * `/`, `%`, `<`, `>`, `<=` and `>=` are NOT sign-agnostic. Every
//     `HarcWide` implementation of them is unsigned, and `expr.rs`
//     emits a bare `<` for a `sint` too (the only signed-wide compare,
//     `harc_wide_slt`, is reached from covergroup lowering alone).
//     Defining them would answer `w < 0` on a negative `sint<1024>`
//     with false instead of failing to build.
//   * Sign-agnosticism does NOT survive a width change. An earlier
//     version defined the six for `HarcWide<A>` against `HarcWide<B>`
//     as well, widening both with `harc_wide_zext`. Widening is where
//     the sign matters — zero-extending a negative `sint<160>` into
//     256 bits turns -1 into 2^160-1 — so that overload answered
//     `b + a` as `b + (2^160 - 1)` while `b + (-1)`, through the
//     integer overload right beside it, answered correctly. Two halves
//     of one macro disagreeing about one value.
//
// Both shapes are refused at lowering instead, by
// `reject_unbuildable_wide_operator` in `src/ir/lower/exprs.rs`, with
// the grade v1 measurably earns: v1 emits the same expression and its
// C++ does not compile either. A refusal is the honest outcome until
// the emitter carries signedness into an explicit widening cast.
#define HARC_WIDE_MIXED_OP(op)                                                                  \
    template<std::size_t N, typename T,                                                         \
             typename = std::enable_if_t<std::is_integral_v<T> || std::is_enum_v<T>>>           \
    inline HarcWide<N> operator op(const HarcWide<N>& lhs, T rhs) {                             \
        return lhs op HarcWide<N>(rhs);                                                         \
    }                                                                                           \
    template<std::size_t N, typename T,                                                         \
             typename = std::enable_if_t<std::is_integral_v<T> || std::is_enum_v<T>>>           \
    inline HarcWide<N> operator op(T lhs, const HarcWide<N>& rhs) {                             \
        return HarcWide<N>(lhs) op rhs;                                                         \
    }

HARC_WIDE_MIXED_OP(+)
HARC_WIDE_MIXED_OP(-)
HARC_WIDE_MIXED_OP(*)
HARC_WIDE_MIXED_OP(&)
HARC_WIDE_MIXED_OP(|)
HARC_WIDE_MIXED_OP(^)
#undef HARC_WIDE_MIXED_OP

template<std::size_t N>
inline HarcWide<N> harc_wide_negate(HarcWide<N> value, unsigned width) {
    value = harc_wide_mask_bits(value, width);
    return harc_wide_mask_bits((~value) + HarcWide<N>(1), width);
}

template<std::size_t N>
inline HarcWide<N> harc_wide_sdiv(HarcWide<N> lhs, HarcWide<N> rhs, unsigned width) {
    lhs = harc_wide_mask_bits(lhs, width);
    rhs = harc_wide_mask_bits(rhs, width);
    if (harc_wide_is_zero(rhs) || width == 0) return HarcWide<N>();
    const bool lhs_negative = harc_wide_get_bit(lhs, width - 1);
    const bool rhs_negative = harc_wide_get_bit(rhs, width - 1);
    if (lhs_negative) lhs = harc_wide_negate(lhs, width);
    if (rhs_negative) rhs = harc_wide_negate(rhs, width);
    HarcWide<N> quotient = lhs / rhs;
    return lhs_negative != rhs_negative ? harc_wide_negate(quotient, width) : quotient;
}

template<std::size_t N>
inline HarcWide<N> harc_wide_smod(HarcWide<N> lhs, HarcWide<N> rhs, unsigned width) {
    lhs = harc_wide_mask_bits(lhs, width);
    rhs = harc_wide_mask_bits(rhs, width);
    if (harc_wide_is_zero(rhs) || width == 0) return lhs;
    const bool lhs_negative = harc_wide_get_bit(lhs, width - 1);
    const bool rhs_negative = harc_wide_get_bit(rhs, width - 1);
    if (lhs_negative) lhs = harc_wide_negate(lhs, width);
    if (rhs_negative) rhs = harc_wide_negate(rhs, width);
    HarcWide<N> remainder = lhs % rhs;
    return lhs_negative ? harc_wide_negate(remainder, width) : remainder;
}

template<typename T>
struct HarcBusSignalRef {
    std::function<T()> read_fn;
    std::function<void(T)> write_fn;

    T harc_read() const { return read_fn(); }

    operator T() const { return harc_read(); }

    template<typename Val>
    void harc_write(Val val) const {
        write_fn(T(val));
    }

    template<typename Val>
    HarcBusSignalRef& operator=(Val val) {
        harc_write(val);
        return *this;
    }
};

// C++17-compatible detection of the `harc_write`/`harc_read` accessor
// members carried by `HarcBusSignalRef`. `requires` expressions would be
// clearer, but `arch sim` compiles the TB with `-std=c++17` (non-parallel
// thread sim), where concepts are unavailable.
template<typename Sig, typename Val, typename = void>
struct has_harc_write_member : std::false_type {};

template<typename Sig, typename Val>
struct has_harc_write_member<
    Sig,
    Val,
    std::void_t<decltype(std::declval<Sig&>().harc_write(std::declval<Val>()))>>
    : std::true_type {};

template<typename Sig, typename = void>
struct has_harc_read_member : std::false_type {};

template<typename Sig>
struct has_harc_read_member<
    Sig,
    std::void_t<decltype(std::declval<const Sig&>().harc_read())>>
    : std::true_type {};

template<typename Sig, typename Val>
inline void harc_assign(Sig& sig, Val val) {
    if constexpr (has_harc_write_member<Sig, Val>::value) {
        sig.harc_write(val);
    } else if constexpr (std::is_assignable_v<Sig&, Val>) {
        sig = val;
    } else if constexpr (std::is_arithmetic_v<Sig>) {
        if constexpr (is_harc_wide_v<Val>) {
            sig = static_cast<Sig>(static_cast<uint64_t>(val));
        } else {
            sig = static_cast<Sig>(val);
        }
    } else {
        // VlWide<N>: write low words and zero anything beyond.
        constexpr std::size_t N = sizeof(Sig) / sizeof(uint32_t);
        if constexpr (is_harc_wide_v<Val>) {
            constexpr std::size_t M = harc_wide_words<std::remove_cv_t<std::remove_reference_t<Val>>>::value;
            for (std::size_t i = 0; i < N; ++i) sig[i] = (i < M) ? val.words[i] : 0u;
        } else {
            const _harc_u128 v = static_cast<_harc_u128>(val);
            for (std::size_t i = 0; i < N; ++i) {
                sig[i] = (i < 4) ? static_cast<uint32_t>(v >> (32 * i)) : 0u;
            }
        }
    }
}

template<typename Sig>
inline auto harc_read(const Sig& sig) {
    if constexpr (has_harc_read_member<Sig>::value) {
        return sig.harc_read();
    } else if constexpr (std::is_arithmetic_v<Sig>) {
        return static_cast<_harc_u128>(sig);
    } else if constexpr (harc_is_accessor_proxy_v<Sig>) {
        // Co-sim accessor proxy (harc_cosim_rt.h SigProxy): a <= 64-bit
        // scalar behind a DPI accessor, not a word-array wide.
        return static_cast<_harc_u128>(static_cast<uint64_t>(sig));
    } else {
        constexpr std::size_t N = sizeof(Sig) / sizeof(uint32_t);
        HarcWide<N> v;
        for (std::size_t i = 0; i < N; ++i) v.words[i] = static_cast<uint32_t>(sig[i]);
        return v;
    }
}

// Preserve the exact host-side shape of a DUT port sampled before an
// interpolation subexpression with side effects. Arithmetic scalars,
// Verilator VlWide/VlUnpacked wrappers, and other copyable proxy objects copy
// by value. A native C array needs an explicit std::array copy so it can live
// across loop-switch CFG cases without decaying to a pointer.
template<typename Sig>
    requires (!std::is_array_v<Sig>)
inline auto harc_port_snapshot(const Sig& sig) {
    return sig;
}

template<typename Elem, std::size_t N>
inline auto harc_port_snapshot(const Elem (&sig)[N]) {
    std::array<Elem, N> out{};
    for (std::size_t i = 0; i < N; ++i) out[i] = sig[i];
    return out;
}

inline uint64_t harc_bits(_harc_u128 value, uint32_t hi, uint32_t lo) {
    if (hi < lo) return 0;
    if (hi >= 128 || lo >= 128) return 0;
    const uint32_t width = hi - lo + 1;
    const _harc_u128 shifted = value >> lo;
    if (width >= 64) return static_cast<uint64_t>(shifted);
    const _harc_u128 mask = (static_cast<_harc_u128>(1) << width) - 1;
    return static_cast<uint64_t>(shifted & mask);
}

// BEGIN FORMAL U128 KERNELS
inline _harc_u128 harc_mask_u128(unsigned width) {
    if (width >= 128) return ~static_cast<_harc_u128>(0);
    if (width == 0) return 0;
    return (static_cast<_harc_u128>(1) << width) - 1;
}

inline _harc_u128 harc_negate_u128(_harc_u128 value, unsigned width) {
    return (~value + 1) & harc_mask_u128(width);
}

inline _harc_u128 harc_sdiv_u128(_harc_u128 lhs, _harc_u128 rhs, unsigned width) {
    const _harc_u128 mask = harc_mask_u128(width);
    lhs &= mask;
    rhs &= mask;
    if (rhs == 0 || width == 0) return 0;
    const bool lhs_negative = ((lhs >> (width - 1)) & 1u) != 0;
    const bool rhs_negative = ((rhs >> (width - 1)) & 1u) != 0;
    if (lhs_negative) lhs = harc_negate_u128(lhs, width);
    if (rhs_negative) rhs = harc_negate_u128(rhs, width);
    const _harc_u128 quotient = lhs / rhs;
    return lhs_negative != rhs_negative ? harc_negate_u128(quotient, width) : quotient;
}

inline _harc_u128 harc_smod_u128(_harc_u128 lhs, _harc_u128 rhs, unsigned width) {
    const _harc_u128 mask = harc_mask_u128(width);
    lhs &= mask;
    rhs &= mask;
    if (rhs == 0 || width == 0) return lhs;
    const bool lhs_negative = ((lhs >> (width - 1)) & 1u) != 0;
    const bool rhs_negative = ((rhs >> (width - 1)) & 1u) != 0;
    if (lhs_negative) lhs = harc_negate_u128(lhs, width);
    if (rhs_negative) rhs = harc_negate_u128(rhs, width);
    const _harc_u128 remainder = lhs % rhs;
    return lhs_negative ? harc_negate_u128(remainder, width) : remainder;
}

inline bool harc_slt_u128(_harc_u128 lhs, _harc_u128 rhs, unsigned width) {
    lhs &= harc_mask_u128(width);
    rhs &= harc_mask_u128(width);
    if (width == 0) return false;
    const bool lhs_negative = ((lhs >> (width - 1)) & 1u) != 0;
    const bool rhs_negative = ((rhs >> (width - 1)) & 1u) != 0;
    if (lhs_negative != rhs_negative) return lhs_negative;
    return lhs < rhs;
}

inline _harc_u128 harc_trunc_u128(_harc_u128 value, unsigned width) {
    return value & harc_mask_u128(width);
}

inline _harc_u128 harc_shl_u128(_harc_u128 value, uint64_t shift, unsigned width) {
    if (shift >= 128) return 0;
    return harc_trunc_u128(value << shift, width);
}

inline _harc_u128 harc_shr_u128(_harc_u128 value, uint64_t shift, unsigned width) {
    if (shift >= width || shift >= 128) return 0;
    return harc_trunc_u128(value, width) >> shift;
}

inline _harc_u128 harc_ashr_u128(_harc_u128 value, uint64_t shift, unsigned width) {
    value = harc_trunc_u128(value, width);
    if (width == 0) return 0;
    const bool negative = ((value >> (width - 1)) & 1u) != 0;
    if (shift >= width) return negative ? harc_mask_u128(width) : static_cast<_harc_u128>(0);
    _harc_u128 out = value >> shift;
    if (negative && shift != 0) {
        out |= harc_mask_u128(width) & ~harc_mask_u128(width - shift);
    }
    return harc_trunc_u128(out, width);
}

// END FORMAL U128 KERNELS

template<std::size_t N>
inline HarcWide<N> harc_wide_ashr(HarcWide<N> value, uint64_t shift, unsigned width) {
    value = harc_wide_mask_bits(value, width);
    if (width == 0) return HarcWide<N>();
    const bool negative = harc_wide_get_bit(value, width - 1);
    if (shift >= width) {
        HarcWide<N> out;
        if (negative) {
            for (unsigned bit = 0; bit < width; ++bit) harc_wide_set_bit(out, bit);
        }
        return out;
    }
    HarcWide<N> out = value >> shift;
    if (negative) {
        for (unsigned bit = width - static_cast<unsigned>(shift); bit < width; ++bit) {
            harc_wide_set_bit(out, bit);
        }
    }
    return harc_wide_mask_bits(out, width);
}

inline _harc_u128 harc_sext_u128(_harc_u128 value, unsigned source_width, unsigned dest_width) {
    value &= harc_mask_u128(source_width);
    if (source_width == 0 || dest_width == 0) return 0;
    if (source_width >= dest_width) return value & harc_mask_u128(dest_width);
    const _harc_u128 sign = static_cast<_harc_u128>(1) << (source_width - 1);
    if ((value & sign) == 0) return value & harc_mask_u128(dest_width);
    const _harc_u128 fill = harc_mask_u128(dest_width) & ~harc_mask_u128(source_width);
    return (value | fill) & harc_mask_u128(dest_width);
}

// ── Scalar-tier shifts (<= 64-bit carriers) ─────────────────────────────────
//
// A <= 64-bit HARC value is evaluated in its 64-bit host carrier, so a shift
// count of 64 or more shifts every bit out: `<<` and logical `>>` give 0, an
// arithmetic `>>` gives the sign fill (0 or -1). C++ leaves `x << 64` and
// `x >> 64` undefined (arm64 and x86-64 both reduce the count mod 64), so the
// emitted code must never spell a bare shift with an unclamped count. A
// negative signed count reaches here converted to `uint64_t` and therefore
// saturates too. The > 64-bit tiers saturate at their declared width through
// `harc_shl_u128` / `harc_shr_u128` / `harc_ashr_u128` and the wide helpers.
inline uint64_t harc_shl_u64(uint64_t value, uint64_t shift) {
    return shift >= 64 ? 0 : (value << shift);
}

inline uint64_t harc_shr_u64(uint64_t value, uint64_t shift) {
    return shift >= 64 ? 0 : (value >> shift);
}

inline int64_t harc_ashr_i64(int64_t value, uint64_t shift) {
    if (shift >= 64) return value < 0 ? -1 : 0;
    return value >> shift;
}

// Declared-width shifts for a `uint<W>` / `sint<W>` operand with W < 64. A
// shift does not widen (ARCH, IEEE 1800 §11.6.1): the result keeps the left
// operand's width W, so `<<` drops the bits shifted past W and any count
// >= W shifts everything out. The operand is first normalized to its W-bit
// value (masked, or sign-extended from bit W - 1); a signed result is the
// sign-extended W-bit value, like every `sint<W>` in its `int64_t` carrier.
inline uint64_t harc_mask_u64(unsigned width) {
    return width >= 64 ? ~0ULL : ((1ULL << width) - 1);
}

inline int64_t harc_sext_i64(uint64_t value, unsigned width) {
    if (width == 0) return 0;
    if (width >= 64) return static_cast<int64_t>(value);
    const unsigned fill = 64 - width;
    return static_cast<int64_t>(value << fill) >> fill;
}

inline uint64_t harc_shl_uw(uint64_t value, uint64_t shift, unsigned width) {
    if (shift >= width) return 0;
    return (value << shift) & harc_mask_u64(width);
}

inline int64_t harc_shl_iw(int64_t value, uint64_t shift, unsigned width) {
    if (shift >= width) return 0;
    return harc_sext_i64(static_cast<uint64_t>(value) << shift, width);
}

inline uint64_t harc_shr_uw(uint64_t value, uint64_t shift, unsigned width) {
    if (shift >= width) return 0;
    return (value & harc_mask_u64(width)) >> shift;
}

inline int64_t harc_ashr_iw(int64_t value, uint64_t shift, unsigned width) {
    const int64_t v = harc_sext_i64(static_cast<uint64_t>(value), width);
    if (shift >= width) return v < 0 ? -1 : 0;
    return v >> shift;
}

// ── Runtime arithmetic faults ───────────────────────────────────────────────
//
// Division or modulo by zero, and signed `MIN / -1` / `MIN % -1` at the
// operation's declared width, are runtime FATAL errors at every width (the
// constant folder rejects the same expressions at compile time). The checked
// entry points below test the operands and report through an installed
// reporter, the same shape as the empty-queue path in `harc_queue_rt.h`: the
// generated `run_<Test>()` prologue installs `HarcArithFatalScope`, whose
// reporter logs a FATAL line, bumps the error count and sets the fatal flag,
// so the run stops at the next scheduler tick with its log and trace intact.
// The faulting expression itself yields a deterministic value (0, or the
// wrapped dividend for `MIN / -1`) — never C++ undefined behaviour.
//
// The unchecked kernels (`harc_sdiv_u128`, `harc_wide_sdiv`, the `HarcWide`
// `operator/`, ...) keep their documented zero-divisor policies; emitted code
// reaches them only through these guards, after the fault cases are excluded.
inline std::function<void(const char*)> harc_arith_fatal_reporter;

// Backstop with no reporter installed (a unit test, or a caller outside a
// generated run): there is no test context to fail through, so abort loudly
// rather than continue with a silently wrong value.
[[noreturn]] inline void harc_arith_fatal_abort(const char* message) {
    std::fflush(stdout);
    std::fprintf(stderr, "HARC-ERROR: %s\n", message);
    std::fflush(stderr);
    std::abort();
}

inline void harc_arith_fatal(const char* message) {
    if (harc_arith_fatal_reporter) {
        harc_arith_fatal_reporter(message);
        return;
    }
    harc_arith_fatal_abort(message);
}

// Installs `report` as the arithmetic-fault reporter for its own lifetime.
struct HarcArithFatalScope {
    std::function<void(const char*)> previous;

    explicit HarcArithFatalScope(std::function<void(const char*)> report)
        : previous(std::move(harc_arith_fatal_reporter)) {
        harc_arith_fatal_reporter = std::move(report);
    }
    ~HarcArithFatalScope() {
        harc_arith_fatal_reporter = std::move(previous);
    }
    HarcArithFatalScope(const HarcArithFatalScope&) = delete;
    HarcArithFatalScope& operator=(const HarcArithFatalScope&) = delete;
};

inline constexpr const char* harc_div_zero_message = "runtime arithmetic error: division by zero";
inline constexpr const char* harc_mod_zero_message = "runtime arithmetic error: modulo by zero";
inline constexpr const char* harc_div_overflow_message =
    "runtime arithmetic error: signed division overflow (MIN / -1)";
inline constexpr const char* harc_mod_overflow_message =
    "runtime arithmetic error: signed modulo overflow (MIN % -1)";

template<typename T>
inline bool harc_value_is_zero(const T& value) {
    if constexpr (is_harc_wide_v<T>) {
        return harc_wide_is_zero(value);
    } else {
        return value == 0;
    }
}

// Unsigned (or width-erased) division at any carrier tier: the operator the
// emitter used to spell bare, behind a zero-divisor guard.
template<typename A, typename B>
inline auto harc_checked_div(const A& lhs, const B& rhs) -> decltype(lhs / rhs) {
    if (harc_value_is_zero(rhs)) {
        harc_arith_fatal(harc_div_zero_message);
        return decltype(lhs / rhs){};
    }
    return lhs / rhs;
}

template<typename A, typename B>
inline auto harc_checked_mod(const A& lhs, const B& rhs) -> decltype(lhs % rhs) {
    if (harc_value_is_zero(rhs)) {
        harc_arith_fatal(harc_mod_zero_message);
        return decltype(lhs % rhs){};
    }
    return lhs % rhs;
}

// Signed <= 64-bit division. `width` is the operation's declared width; the
// carrier holds the sign-extended value, so MIN is -(2^(width-1)).
inline bool harc_is_smin_i64(int64_t value, unsigned width) {
    if (width == 0 || width >= 64) return value == INT64_MIN;
    return value == -(static_cast<int64_t>(1) << (width - 1));
}

inline int64_t harc_sdiv_i64(int64_t lhs, int64_t rhs, unsigned width) {
    if (rhs == 0) {
        harc_arith_fatal(harc_div_zero_message);
        return 0;
    }
    if (rhs == -1 && harc_is_smin_i64(lhs, width)) {
        harc_arith_fatal(harc_div_overflow_message);
        return lhs;
    }
    return lhs / rhs;
}

inline int64_t harc_smod_i64(int64_t lhs, int64_t rhs, unsigned width) {
    if (rhs == 0) {
        harc_arith_fatal(harc_mod_zero_message);
        return 0;
    }
    if (rhs == -1 && harc_is_smin_i64(lhs, width)) {
        harc_arith_fatal(harc_mod_overflow_message);
        return 0;
    }
    return lhs % rhs;
}

// Signed 65..128-bit division over the `_harc_u128` carrier.
inline bool harc_is_smin_u128(_harc_u128 value, unsigned width) {
    if (width == 0) return false;
    return (value & harc_mask_u128(width)) == (static_cast<_harc_u128>(1) << (width - 1));
}

inline bool harc_is_minus_one_u128(_harc_u128 value, unsigned width) {
    return width != 0 && (value & harc_mask_u128(width)) == harc_mask_u128(width);
}

inline _harc_u128 harc_sdiv_u128_checked(_harc_u128 lhs, _harc_u128 rhs, unsigned width) {
    if ((rhs & harc_mask_u128(width)) == 0) {
        harc_arith_fatal(harc_div_zero_message);
        return 0;
    }
    if (harc_is_minus_one_u128(rhs, width) && harc_is_smin_u128(lhs, width)) {
        harc_arith_fatal(harc_div_overflow_message);
        return lhs & harc_mask_u128(width);
    }
    return harc_sdiv_u128(lhs, rhs, width);
}

inline _harc_u128 harc_smod_u128_checked(_harc_u128 lhs, _harc_u128 rhs, unsigned width) {
    if ((rhs & harc_mask_u128(width)) == 0) {
        harc_arith_fatal(harc_mod_zero_message);
        return 0;
    }
    if (harc_is_minus_one_u128(rhs, width) && harc_is_smin_u128(lhs, width)) {
        harc_arith_fatal(harc_mod_overflow_message);
        return 0;
    }
    return harc_smod_u128(lhs, rhs, width);
}

// Signed > 128-bit division over `HarcWide<N>`.
template<std::size_t N>
inline bool harc_wide_is_smin(HarcWide<N> value, unsigned width) {
    if (width == 0) return false;
    value = harc_wide_mask_bits(value, width);
    HarcWide<N> min;
    harc_wide_set_bit(min, width - 1);
    return value == min;
}

template<std::size_t N>
inline bool harc_wide_is_minus_one(HarcWide<N> value, unsigned width) {
    if (width == 0) return false;
    value = harc_wide_mask_bits(value, width);
    return value == harc_wide_mask_bits(~HarcWide<N>(), width);
}

template<std::size_t N>
inline HarcWide<N> harc_wide_sdiv_checked(HarcWide<N> lhs, HarcWide<N> rhs, unsigned width) {
    if (harc_wide_is_zero(harc_wide_mask_bits(rhs, width))) {
        harc_arith_fatal(harc_div_zero_message);
        return HarcWide<N>();
    }
    if (harc_wide_is_minus_one(rhs, width) && harc_wide_is_smin(lhs, width)) {
        harc_arith_fatal(harc_div_overflow_message);
        return harc_wide_mask_bits(lhs, width);
    }
    return harc_wide_sdiv(lhs, rhs, width);
}

template<std::size_t N>
inline HarcWide<N> harc_wide_smod_checked(HarcWide<N> lhs, HarcWide<N> rhs, unsigned width) {
    if (harc_wide_is_zero(harc_wide_mask_bits(rhs, width))) {
        harc_arith_fatal(harc_mod_zero_message);
        return HarcWide<N>();
    }
    if (harc_wide_is_minus_one(rhs, width) && harc_wide_is_smin(lhs, width)) {
        harc_arith_fatal(harc_mod_overflow_message);
        return HarcWide<N>();
    }
    return harc_wide_smod(lhs, rhs, width);
}

// Width-aware equality for one scalar record field: two values are equal iff
// their low `width` bits are. The bits above a field's declared width are
// carrier padding, and producers disagree about it (a sign-extending store
// fills it with ones, a masking helper clears it), so a raw carrier `==`
// could call two equal records unequal.
template<typename T>
inline bool harc_eq_width(const T& lhs, const T& rhs, unsigned width) {
    if constexpr (is_harc_wide_v<T>) {
        return harc_wide_mask_bits(lhs, width) == harc_wide_mask_bits(rhs, width);
    } else {
        const _harc_u128 mask = harc_mask_u128(width);
        return (static_cast<_harc_u128>(lhs) & mask) == (static_cast<_harc_u128>(rhs) & mask);
    }
}

template<typename T, std::size_t L>
inline bool harc_eq_width(const std::array<T, L>& lhs, const std::array<T, L>& rhs, unsigned width) {
    for (std::size_t i = 0; i < L; ++i) {
        if (!harc_eq_width(lhs[i], rhs[i], width)) return false;
    }
    return true;
}

template<typename T>
inline bool harc_eq_width(const std::vector<T>& lhs, const std::vector<T>& rhs, unsigned width) {
    if (lhs.size() != rhs.size()) return false;
    for (std::size_t i = 0; i < lhs.size(); ++i) {
        if (!harc_eq_width(lhs[i], rhs[i], width)) return false;
    }
    return true;
}

template<std::size_t N>
inline uint64_t harc_bits(const HarcWide<N>& value, uint32_t hi, uint32_t lo) {
    if (hi < lo || hi >= N * 32 || lo >= N * 32) return 0;
    const uint32_t width = hi - lo + 1;
    uint64_t out = 0;
    const uint32_t capped = width > 64 ? 64 : width;
    for (uint32_t b = 0; b < capped; ++b) {
        const uint32_t src = lo + b;
        const uint32_t word = src / 32;
        const uint32_t bit = src % 32;
        if ((value.words[word] >> bit) & 1u) out |= (uint64_t{1} << b);
    }
    return out;
}

// ── Packed DUT port lane / scalar bit access ─────────────────────────
// A `Vec<Bus, N>` port (or any multi-lane bus port) flattens in
// `arch build`'s SystemVerilog to a PACKED vector that Verilator
// exposes as a single packed C++ scalar (`CData`/`SData`/`IData`/…):
//
//   input logic [2:0]                 m_ar_valid   → uint8_t  m_ar_valid;   (W=1)
//   input logic [2:0][MASTER_ID_W-1:0] m_ar_id     → uint16_t m_ar_id;      (W=3)
//
// Lane `i` lives at bits `[i*W +: W]`. The ARCH native sim, by contrast,
// exposes the very same port as a true C++ array (`uint8_t m_ar_id[3]`),
// where lane `i` is just `m_ar_id[i]`. A native scalar `UInt<N>` port is
// also a C++ integer, so its HARC bit-select `dut.scalar[i]` needs the
// packed branch with W=1. These helpers lower both shapes correctly from
// the same generated C++ by branching on the concrete C++ port type.
//
// `W` is the per-lane bit-width, supplied by the TB codegen from the SV
// port shape (defaults to 1 for single-dimension lanes). The packed
// branch read-extracts / read-modify-writes the `W`-bit field; the
// array branch ignores `W` and indexes directly (so genuine unpacked
// `Vec` ports — which Verilator keeps as C++ arrays — are untouched).

// A packed port whose total width exceeds 64 bits is exposed by
// Verilator as a `VlWide<NW>` (array of 32-bit words), which is neither
// a C array nor an arithmetic scalar. `harc_vec_lane_is_word_array`
// detects that case so the lane helpers extract/deposit word-by-word
// instead of going through `_harc_u128` (which can't hold the whole
// signal). Detection: not an array, not arithmetic, and indexable with
// `[]` yielding a word.
template<typename Sig, typename = void>
struct harc_vec_lane_is_word_array : std::false_type {};
template<typename Sig>
struct harc_vec_lane_is_word_array<
    Sig,
    std::void_t<decltype(std::declval<const Sig&>()[0])>>
    : std::bool_constant<!std::is_array_v<Sig> && !std::is_arithmetic_v<Sig>> {};

template<unsigned W, typename Sig>
inline auto harc_vec_lane_read(const Sig& sig, std::size_t lane) {
    static_assert(W <= 64, "HARC packed lane reads support at most 64-bit lanes");
    if constexpr (std::is_array_v<Sig>) {
        // Native-sim array port (and Verilator `unpacked Vec` ports):
        // lane is a real element.
        return harc_read(sig[lane]);
    } else if constexpr (harc_vec_lane_is_word_array<Sig>::value) {
        // Verilator packed-vector port wider than 64b (`VlWide<NW>`):
        // extract the `W`-bit lane field word-by-word. `W` for such
        // ports is ≤64 (per-lane payload), so a uint64 result suffices.
        const unsigned lo = static_cast<unsigned>(lane) * W;
        uint64_t out = 0;
        const unsigned capped = W > 64 ? 64 : W;
        for (unsigned b = 0; b < capped; ++b) {
            const unsigned src = lo + b;
            const unsigned word = src / 32;
            const unsigned bit = src % 32;
            if ((static_cast<uint32_t>(sig[word]) >> bit) & 1u) {
                out |= (uint64_t{1} << b);
            }
        }
        return out;
    } else {
        // Verilator packed-vector port ≤64b: lane is a `W`-bit field.
        const _harc_u128 v = static_cast<_harc_u128>(sig);
        const _harc_u128 shifted = v >> (static_cast<_harc_u128>(lane) * W);
        return static_cast<_harc_u128>(shifted & harc_mask_u128(W));
    }
}

template<unsigned W, typename Sig, typename Val>
inline void harc_vec_lane_write(Sig& sig, std::size_t lane, Val val) {
    static_assert(W <= 64, "HARC packed lane writes support at most 64-bit lanes");
    if constexpr (std::is_array_v<Sig>) {
        harc_assign(sig[lane], val);
    } else if constexpr (harc_vec_lane_is_word_array<Sig>::value) {
        // Read-modify-write the `W`-bit lane field of a `VlWide<NW>`
        // port, word-by-word.
        const unsigned lo = static_cast<unsigned>(lane) * W;
        const uint64_t v = static_cast<uint64_t>(val);
        const unsigned capped = W > 64 ? 64 : W;
        for (unsigned b = 0; b < capped; ++b) {
            const unsigned src = lo + b;
            const unsigned word = src / 32;
            const unsigned bit = src % 32;
            const uint32_t bitval = static_cast<uint32_t>((v >> b) & 1u);
            uint32_t w = static_cast<uint32_t>(sig[word]);
            w = (w & ~(uint32_t{1} << bit)) | (bitval << bit);
            sig[word] = w;
        }
    } else {
        // Read-modify-write the `W`-bit lane field in the packed scalar.
        using Bare = std::remove_cv_t<std::remove_reference_t<Sig>>;
        const unsigned shift = static_cast<unsigned>(lane) * W;
        const _harc_u128 field_mask = harc_mask_u128(W) << shift;
        const _harc_u128 ins =
            (static_cast<_harc_u128>(static_cast<uint64_t>(val)) & harc_mask_u128(W)) << shift;
        const _harc_u128 cur = static_cast<_harc_u128>(sig);
        if constexpr (harc_is_accessor_proxy_v<Bare>) {
            // Co-sim accessor proxy: assign through its uint64_t path —
            // scalar proxies only exist for <=64-bit ports, so the
            // truncation is exact.
            sig = static_cast<uint64_t>((cur & ~field_mask) | ins);
        } else {
            sig = static_cast<Bare>((cur & ~field_mask) | ins);
        }
    }
}

// ── Wider-than-128-bit support ───────────────────────────────────────
// 65–128b values flow through `_harc_u128` (above). For wider signals
// (256, 512, 1024, … up to arbitrary `VlWide<N>`), the natural surface
// is a word-array literal: `dut.wdata = 0x<N hex digits>` lowers in
// the codegen to a word-array initializer-list and routes through
// these helpers. Words are LSB-first to match Verilator's `VlWide`
// layout (word 0 = bits[31:0], word 1 = bits[63:32], …).
//
// `harc_assign_words` writes the literal into the signal, padding any
// extra signal words with zero. `harc_eq_words` compares word-by-word,
// treating any unspecified words as zero on both sides.

template<typename Sig>
inline void harc_assign_words(Sig& sig, std::initializer_list<uint32_t> words) {
    if constexpr (std::is_arithmetic_v<Sig>) {
        // Narrow signal — pack the low 1–2 words into a uint64.
        auto it = words.begin();
        uint64_t v = 0;
        if (it != words.end()) v  = static_cast<uint64_t>(*it++);
        if (it != words.end()) v |= static_cast<uint64_t>(*it++) << 32;
        // Extra words beyond uint64 capacity are dropped (would set
        // bits the signal can't hold anyway).
        sig = static_cast<Sig>(v);
    } else {
        constexpr std::size_t N = sizeof(Sig) / sizeof(uint32_t);
        std::size_t i = 0;
        for (auto w : words) {
            if (i < N) sig[i] = w;
            ++i;
        }
        for (std::size_t j = i; j < N; ++j) sig[j] = 0;
    }
}

// Number of 32-bit words a signal can physically hold. For Verilator
// `VlWide<N>` ports this is `N`; for plain arithmetic signals it is the
// `sizeof`-derived word count (1 for ≤32b, 2 for ≤64b).
template<typename Sig>
inline constexpr std::size_t harc_sig_word_capacity() {
    if constexpr (std::is_arithmetic_v<Sig>) {
        return sizeof(Sig) / sizeof(uint32_t) == 0 ? 1
             : sizeof(Sig) / sizeof(uint32_t);
    } else {
        return sizeof(Sig) / sizeof(uint32_t);
    }
}

// Over-width guard for word-list assignment. `ReqWords` is the number of
// 32-bit words the *value* of the literal actually needs (i.e. the index
// of its highest set bit, divided into words and rounded up). The codegen
// computes it from the literal's value — leading-zero words do NOT count,
// so a literal written wider than necessary but whose value fits is fine.
//
// When `ReqWords` exceeds the signal's physical word capacity the
// `static_assert` fails at C++ compile time, turning a previously-silent
// truncation (high words dropped / data misaligned) into a hard,
// named build error. See `docs` and the HARC-side diagnostic that
// precomputes `ReqWords` in `cpp_tb.rs`.
template<std::size_t ReqWords, typename Sig>
inline void harc_assign_words_checked(Sig& sig,
                                      std::initializer_list<uint32_t> words) {
    static_assert(ReqWords <= harc_sig_word_capacity<Sig>(),
                  "HARC: literal value is too wide for the target port/signal "
                  "(its required bit width exceeds the port width); the high "
                  "bits would be silently dropped. Narrow the literal so its "
                  "value fits, or widen the port.");
    harc_assign_words(sig, words);
}

// Inline hex formatter for 65–128-bit values used by the printf-style
// interpolation lowering. Constructed as a temporary in the printf
// arg list:
//
//   sim_log_line("INFO", "ct=0x%s",
//                (const char*)HarcHexBuf128(harc_read(dut->x), 32, false));
//
// The temporary's lifetime extends through the full surrounding
// expression (the printf call), so the returned `const char*` is
// valid for the duration of the printf. Each call site instantiates
// its own temporary, so multiple wide-hex args in one printf don't
// clobber each other (each has its own on-stack buffer).
//
// `_harc_u128` is up to 32 hex digits; `width` is clamped to that
// range. Narrower than 1 is also clamped (to 1) so no zero-length
// formatting.
struct HarcHexBuf128 {
    char buf[40];
    HarcHexBuf128(_harc_u128 v, int width, bool upper) {
        const char* hex = upper ? "0123456789ABCDEF" : "0123456789abcdef";
        if (width < 1) width = 1;
        if (width > 32) width = 32;
        for (int i = width - 1; i >= 0; --i) {
            buf[i] = hex[(uint32_t)(v & 0xf)];
            v >>= 4;
        }
        buf[width] = '\0';
    }
    operator const char*() const { return buf; }
};

struct HarcHexBufWide {
    char buf[260];

    template<typename T>
    HarcHexBufWide(const T& v, int width, bool upper) {
        const char* hex = upper ? "0123456789ABCDEF" : "0123456789abcdef";
        if (width < 1) width = 1;
        if (width > 256) width = 256;
        for (int i = 0; i < width; ++i) buf[i] = '0';
        if constexpr (is_harc_wide_v<T>) {
            constexpr std::size_t N = harc_wide_words<std::remove_cv_t<std::remove_reference_t<T>>>::value;
            for (std::size_t wi = 0; wi < N; ++wi) {
                uint32_t word = v.words[wi];
                for (int nib = 0; nib < 8; ++nib) {
                    int pos = width - 1 - static_cast<int>(wi * 8 + nib);
                    if (pos >= 0) {
                        buf[pos] = hex[word & 0xfu];
                    }
                    word >>= 4;
                }
            }
        } else {
            _harc_u128 tmp = static_cast<_harc_u128>(v);
            for (int i = width - 1; i >= 0; --i) {
                buf[i] = hex[static_cast<uint32_t>(tmp & 0xf)];
                tmp >>= 4;
            }
        }
        buf[width] = '\0';
    }

    operator const char*() const { return buf; }
};

template<typename Sig>
inline bool harc_eq_words(const Sig& sig, std::initializer_list<uint32_t> words) {
    if constexpr (std::is_arithmetic_v<Sig>) {
        // Pack the literal's low 64 bits.
        auto it = words.begin();
        uint64_t expected = 0;
        if (it != words.end()) expected  = static_cast<uint64_t>(*it++);
        if (it != words.end()) expected |= static_cast<uint64_t>(*it++) << 32;
        // Any further literal words must be zero for equality.
        while (it != words.end()) { if (*it++ != 0) return false; }
        return static_cast<uint64_t>(sig) == expected;
    } else {
        constexpr std::size_t N = sizeof(Sig) / sizeof(uint32_t);
        static_assert(N > 0, "harc_eq_words: signal type has no word representation");
        std::size_t i = 0;
        for (auto w : words) {
            uint32_t s = (i < N) ? static_cast<uint32_t>(sig[i]) : 0u;
            if (s != w) return false;
            ++i;
        }
        // Any remaining signal words must be zero for equality.
        for (std::size_t j = i; j < N; ++j) {
            if (sig[j] != 0) return false;
        }
        return true;
    }
}

struct ThreadScheduler;

// Promise type for HARC coroutines. Returns void (the coroutine's
// effect is on the test's signal state, not a return value); the
// handle is owned by the scheduler via a ThreadSlot.
struct HarcThread {
    struct promise_type {
        // Do not aggregate-initialize the promise from coroutine arguments:
        // a ThreadSlot* argument can otherwise initialize this bool to true.
        promise_type() = default;
        bool fatal_aborted = false;
        HarcThread get_return_object() {
            return HarcThread{ std::coroutine_handle<promise_type>::from_promise(*this) };
        }
        std::suspend_always initial_suspend() noexcept { return {}; }
        std::suspend_always final_suspend()   noexcept { return {}; }
        void return_void() noexcept {}
        void unhandled_exception() noexcept {
            try { throw; }
            catch (const HarcFatalAbort&) { fatal_aborted = true; }
            catch (...) { std::terminate(); }
        }
    };
    std::coroutine_handle<promise_type> h = nullptr;
    HarcThread() = default;
    explicit HarcThread(std::coroutine_handle<promise_type> handle) : h(handle) {}
    HarcThread(const HarcThread&) = delete;
    HarcThread& operator=(const HarcThread&) = delete;
    HarcThread(HarcThread&& other) noexcept : h(other.h) { other.h = nullptr; }
    HarcThread& operator=(HarcThread&& other) noexcept {
        if (this != &other) {
            destroy();
            h = other.h;
            other.h = nullptr;
        }
        return *this;
    }
    ~HarcThread() { destroy(); }
    bool done() const { return !h || h.done(); }
    bool fatal_aborted() const { return h && h.promise().fatal_aborted; }
    void resume() {
        cancellation_point();
        if (h && !h.done()) h.resume();
        if (fatal_aborted()) throw HarcFatalAbort{};
        cancellation_point();
    }
    void destroy() { if (h) { h.destroy(); h = nullptr; } }
};

// State a suspended slot is parked on.
//   Ready            — not currently suspended; will run on next tick().
//   WaitUntil        — resume when pred() returns true at a posedge.
//   WaitUntilTimeout — same as WaitUntil but with a per-slot cycle
//                      countdown; resume when EITHER pred() becomes
//                      true OR cycles_remaining hits 0. The `timed_out`
//                      flag distinguishes the two resume reasons for
//                      the awaiter's return value.
//   WaitCycles       — resume after `cycles_remaining` posedges.
//   Done             — coroutine finished.
enum class WaitKind : uint8_t { Ready, WaitUntil, WaitUntilTimeout, WaitCycles, Done };

// One scheduled coroutine. The scheduler owns these; awaiters mutate
// the fields when a coroutine suspends.
struct ThreadSlot {
    HarcThread thread;
    bool callback_owned = false;
    WaitKind   kind = WaitKind::Ready;
    uint32_t   cycles_remaining = 0;
    std::function<bool()> pred;  // for WaitUntil + WaitUntilTimeout
    /// Set by the scheduler when a `WaitUntilTimeout` slot resumes
    /// because the cycle budget hit 0 (predicate never became true).
    /// `false` when the slot resumes because `pred()` fired first.
    /// Read by `WaitUntilTimeoutAwaiter::await_resume` to return the
    /// "satisfied?" boolean to the coroutine.
    bool timed_out = false;
};

// Awaiter: `co_await wait_until(slot, pred)`. The predicate is captured
// by value into the slot; the lambda's own captures must outlive the
// suspend, which is trivially true since the caller is the same
// coroutine.
struct WaitUntilAwaiter {
    std::function<bool()> pred;
    ThreadSlot* slot;
    bool await_ready() noexcept {
        // Don't short-circuit even when pred is true: the semantics is
        // "resumes at the *next* posedge where pred is true", matching
        // arch's lowered-fsm wait-state behavior. Same-cycle resume
        // would skip the implicit one-cycle quantum.
        return false;
    }
    void await_suspend(std::coroutine_handle<>) noexcept {
        slot->kind = WaitKind::WaitUntil;
        slot->pred = std::move(pred);
    }
    void await_resume() noexcept {}
};

// Awaiter: `co_await wait_cycles(slot, N)`. N must be >= 1; passing
// N == 0 is treated as "no wait" (await_ready returns true).
struct WaitCyclesAwaiter {
    uint32_t n;
    ThreadSlot* slot;
    bool await_ready() noexcept { return n == 0; }
    void await_suspend(std::coroutine_handle<>) noexcept {
        slot->kind = WaitKind::WaitCycles;
        slot->cycles_remaining = n;
    }
    void await_resume() noexcept {}
};

// Awaiter: `co_await wait_until_timeout(slot, pred, max_cycles)`.
//
// Replaces the codegen's previous polling-loop shape
// (`while (!cond) { co_await wait_cycles(_slot, 1); }`) for timed
// `wait until <expr> timeout N cycles fail("…")` (spec §7.9). One
// scheduler round-trip instead of N: the scheduler evaluates `pred`
// each tick (same path as plain WaitUntil) and additionally decrements
// `cycles_remaining`. Resumes when EITHER pred fires OR the countdown
// hits zero; `await_resume()` returns `true` for the former,
// `false` for the latter.
//
// Short-circuit when pred is already true at entry: `await_ready`
// returns true and the coroutine never suspends — matches the
// existing polling-loop semantics where `pred-true-at-entry` doesn't
// wait. The immediate-completion flags are per-awaiter (live in the
// coroutine frame), not on the slot, so a zero-budget wait cannot consume
// stale state left by an earlier suspended wait in the same coroutine.
struct WaitUntilTimeoutAwaiter {
    std::function<bool()> pred;
    ThreadSlot* slot;
    uint32_t max_cycles;
    bool ready_satisfied = false;
    bool completed_immediately = false;

    bool await_ready() noexcept {
        if (pred && pred()) {
            ready_satisfied = true;
            completed_immediately = true;
            return true;
        }
        // N == 0 + pred false: also short-circuit (immediate timeout).
        // Same semantics as the existing polling-loop's
        // `(cycle_count - start) < 0` guard skipping the loop body.
        if (max_cycles == 0) {
            ready_satisfied = false;
            completed_immediately = true;
            return true;
        }
        return false;
    }
    void await_suspend(std::coroutine_handle<>) noexcept {
        slot->kind = WaitKind::WaitUntilTimeout;
        slot->pred = std::move(pred);
        slot->cycles_remaining = max_cycles;
        slot->timed_out = false;
    }
    bool await_resume() noexcept {
        // Short-circuit paths are complete independently of the slot's
        // timed_out state, which may describe a prior wait on this slot.
        // Suspended paths use the scheduler's result for this wait.
        return completed_immediately ? ready_satisfied : !slot->timed_out;
    }
};

// Scheduler: one per test. Owns slot pointers; the slot lifetime is
// the surrounding test class / main scope.
struct ThreadScheduler {
    std::vector<ThreadSlot*> slots;
    // Only callback instances are owned here; run/actor slots remain external.
    std::vector<std::unique_ptr<ThreadSlot>> callback_slots;
    std::vector<std::unordered_set<ThreadSlot*>*> active_passes;
    size_t dispatch_depth = 0;

    void reap_callbacks() {
        if (dispatch_depth) return;
        std::erase_if(slots, [](const auto* slot) {
            return slot->callback_owned && slot->thread.done();
        });
        std::erase_if(callback_slots, [](const auto& slot) { return slot->thread.done(); });
    }
    struct DispatchGuard {
        ThreadScheduler& scheduler;
        explicit DispatchGuard(ThreadScheduler& s) : scheduler(s) { ++s.dispatch_depth; }
        ~DispatchGuard() { if (--scheduler.dispatch_depth == 0) scheduler.reap_callbacks(); }
    };
    ThreadSlot& new_callback() {
        auto& slot = *callback_slots.emplace_back(std::make_unique<ThreadSlot>());
        slot.callback_owned = true;
        slots.push_back(&slot);
        return slot;
    }
    void start_callback(ThreadSlot& slot) {
        DispatchGuard guard(*this);
        // Launching runs up to the first wait. Every enclosing dispatch must
        // respect that wait, including when a launch happens in a nested tick.
        for (auto* pass : active_passes) pass->insert(&slot);
        slot.thread.resume();
        if (slot.thread.done()) slot.kind = WaitKind::Done;
    }
    struct PassGuard {
        ThreadScheduler& scheduler;
        explicit PassGuard(ThreadScheduler& s, std::unordered_set<ThreadSlot*>& resumed)
            : scheduler(s) { scheduler.active_passes.push_back(&resumed); }
        ~PassGuard() { scheduler.active_passes.pop_back(); }
    };

    // Run all initially-Ready slots until they hit their first wait.
    // Called once after coroutines are constructed and before the
    // first posedge — so test setup statements (driving rst, default
    // signal values) run before the DUT samples anything.
    void bootstrap() try {
        DispatchGuard dispatch(*this);
        // A capsule may construct actor coroutines while bootstrapping its
        // run coroutine. Indexing re-reads `slots.size()` and remains valid
        // if that setup appends actor slots; a range iterator would be
        // invalidated by vector growth and could silently skip actors.
        for (std::size_t i = 0; i < slots.size(); ++i) {
            auto* s = slots[i];
            if (s->kind == WaitKind::Ready) {
                s->thread.resume();
                if (s->thread.done()) s->kind = WaitKind::Done;
            }
        }
    } catch (const HarcFatalAbort&) {}

    // Called by the test loop after the posedge eval / checker pass.
    // Semantics:
    //   - WaitCycles slots: decrement; if hits 0, mark Ready.
    //   - WaitUntil  slots: evaluate pred; if true, mark Ready.
    //   - Ready      slots: resume the coroutine until it suspends or
    //                       finishes. Iterated to a fixed point so
    //                       multi-stage cascades (slot A's resume makes
    //                       slot B's predicate true) settle in one
    //                       tick — matching arch's behavior for
    //                       fork/join unconditional transitions.
    //
    // The resumed[] guard prevents a freshly suspended slot from
    // re-firing in the same tick: `wait_cycles(N)` and `wait_until`
    // both promise at-least-one-cycle quantum from the suspend.
    void tick() { tick_except(nullptr); }

    void tick_except(ThreadSlot* excluded) try {
        cancellation_point();
        DispatchGuard dispatch(*this);
        std::unordered_set<ThreadSlot*> resumed;
        PassGuard pass(*this, resumed);

        // Pass 1: advance counters / preds based on prior-tick state.
        const auto initial_size = slots.size();
        for (size_t i = 0; i < initial_size; ++i) {
            auto* s = slots[i];
            if (s == excluded) continue;
            if (s->kind == WaitKind::WaitCycles) {
                if (s->cycles_remaining > 0) --s->cycles_remaining;
                if (s->cycles_remaining == 0) s->kind = WaitKind::Ready;
            } else if (s->kind == WaitKind::WaitUntil) {
                if (s->pred && s->pred()) s->kind = WaitKind::Ready;
            } else if (s->kind == WaitKind::WaitUntilTimeout) {
                // Pred-first: if it fires this cycle, that takes
                // priority over a coincident countdown hit (the user
                // asked "did the condition hold within N cycles?";
                // having it hold at cycle N exactly counts as yes).
                if (s->pred && s->pred()) {
                    s->kind = WaitKind::Ready;
                    s->timed_out = false;
                } else if (s->cycles_remaining > 0) {
                    --s->cycles_remaining;
                    if (s->cycles_remaining == 0) {
                        s->kind = WaitKind::Ready;
                        s->timed_out = true;
                    }
                } else {
                    // cycles_remaining was 0 at entry and pred didn't
                    // fire — defensive; the awaiter's await_ready
                    // short-circuits this case so we shouldn't reach
                    // here in practice.
                    s->kind = WaitKind::Ready;
                    s->timed_out = true;
                }
            }
        }
        // Pass 2 (fixed point): resume Ready slots, then re-check
        // remaining WaitUntil/WaitUntilTimeout preds (a resumed slot
        // may have changed signal state another slot is waiting on).
        bool changed = true;
        while (changed) {
            changed = false;
            for (size_t i = 0; i < slots.size(); ++i) {
                // Callbacks can append scheduler slots during this sweep.
                if (resumed.size() < slots.size())
                    resumed.resize(slots.size(), false);
                if (slots[i] == excluded) continue;
                if (slots[i]->kind == WaitKind::Ready && !resumed.contains(slots[i])) {
                    resumed.insert(slots[i]);
                    slots[i]->thread.resume();
                    if (slots[i]->thread.done()) slots[i]->kind = WaitKind::Done;
                    changed = true;
                }
            }
            for (size_t i = 0; i < slots.size(); ++i) {
                // Callbacks can append scheduler slots during this sweep.
                if (resumed.size() < slots.size())
                    resumed.resize(slots.size(), false);
                if (slots[i] == excluded) continue;
                if (!resumed.contains(slots[i]) && slots[i]->kind == WaitKind::WaitUntil) {
                    if (slots[i]->pred && slots[i]->pred()) {
                        slots[i]->kind = WaitKind::Ready;
                        changed = true;
                    }
                }
                if (!resumed.contains(slots[i]) && slots[i]->kind == WaitKind::WaitUntilTimeout) {
                    // Same priority rule as Pass 1: pred-true wins
                    // over a coincident timeout.
                    if (slots[i]->pred && slots[i]->pred()) {
                        slots[i]->kind = WaitKind::Ready;
                        slots[i]->timed_out = false;
                        changed = true;
                    }
                }
            }
        }
    } catch (const HarcFatalAbort&) {}

    bool all_done() const {
        for (auto* s : slots) if (s->kind != WaitKind::Done) return false;
        return true;
    }
};

inline void harc_destroy_scheduler_threads(ThreadScheduler& scheduler) {
    for (auto* slot : scheduler.slots) {
        if (!slot) continue;
        slot->pred = {};
        slot->thread.destroy();
    }
    scheduler.slots.clear();
    scheduler.callback_slots.clear();
}

// Convenience constructors. Pass the slot the caller is parked in so
// the awaiter can write its suspend state.
inline WaitUntilAwaiter  wait_until (ThreadSlot* s, std::function<bool()> p) { return {std::move(p), s}; }
inline WaitCyclesAwaiter wait_cycles(ThreadSlot* s, uint32_t n)              { return {n, s}; }
inline WaitUntilTimeoutAwaiter wait_until_timeout(
    ThreadSlot* s, std::function<bool()> p, uint32_t n
) {
    return {
        std::move(p), s, n,
        /*ready_satisfied=*/false,
        /*completed_immediately=*/false,
    };
}

// Awaiter: `co_await harc_lifecycle_yield()` (#619 M4b).
//
// Bounces the CURRENT coroutine back to the scheduler WITHOUT touching
// its ThreadSlot's wait state. Used only by the parent-drives-child
// pattern for an out-of-line SUSPENDING testbench-lifecycle coroutine:
// the run coroutine calls the shared lifecycle coroutine's `.resume()`
// directly, so an inner `co_await wait_cycles(_slot, N)` inside the
// child sets the SHARED `_slot`'s wait state (WaitCycles/WaitUntil/…)
// and returns control to the parent. The parent then `co_await`s this
// awaiter to suspend ITSELF on that already-set slot state — leaving
// `slot->kind`/`cycles_remaining`/`pred` exactly as the child wrote
// them, and leaving `slot->thread` pointing at the parent (the run
// coroutine the scheduler already owns). When the scheduler next marks
// the slot Ready and resumes `slot->thread`, the parent wakes here and
// re-drives the child. Net effect: the child's suspensions ARE the
// parent's suspensions on one shared slot — trace-identical to the
// M4a re-inline, which pasted the same `co_await wait_cycles(_slot, …)`
// straight into the run coroutine. `await_ready` is always false so the
// parent always parks once per child suspension (no lost cycle); it
// touches no slot field so it cannot perturb the child's timing.
struct HarcLifecycleYieldAwaiter {
    bool await_ready() noexcept { return false; }
    void await_suspend(std::coroutine_handle<>) noexcept {}
    void await_resume() noexcept {}
};
inline HarcLifecycleYieldAwaiter harc_lifecycle_yield() { return {}; }

// ─── Multi-OS-thread support (Phase 3a) ───────────────────────────────
//
// Atomic spin-wait barrier. ~10–30 ns per round-trip vs ~µs for
// std::condition_variable. Used by emit_main's per-cycle barrier
// dance to synchronize the main thread with N worker threads (one
// per bound-driver/bound-monitor coroutine actor).
//
// Mirrors arch-com's `arch_rt::Barrier` exactly so the two runtimes
// can later be merged. Dual cache-line padding avoids false sharing
// with neighbouring fields — Apple Silicon's strong cache-line
// bouncing penalty makes alignment matter much more than on x86.
//
// Construct with `target` = number of participating threads. Each
// thread calls `wait()` at the synchronization point; all participants
// advance together.
//
// Caveat (matches arch-com's ThreadSimPerf measurements): per-cycle
// barrier sync on Apple Silicon costs ~10s of µs round-trip due to
// P/E core scheduling jitter. With ~µs of per-cycle actor work,
// multi-thread mode is *slower* than single-thread cooperative mode.
// Cycle batching (`run_cycles(K)` API, Phase 3b) is required for
// wall-clock wins. Phase 3a delivers the runtime topology and
// validates correctness against the cooperative baseline; perf comes
// next.
struct alignas(64) Barrier {
    alignas(64) std::atomic<uint32_t> count{0};
    alignas(64) std::atomic<uint32_t> generation{0};
    uint32_t target;
    explicit Barrier(uint32_t target) : target(target) {}
    void wait() {
        uint32_t gen = generation.load(std::memory_order_acquire);
        if (count.fetch_add(1, std::memory_order_acq_rel) + 1 == target) {
            count.store(0, std::memory_order_release);
            generation.fetch_add(1, std::memory_order_release);
        } else {
            // Spin briefly, then yield to avoid pegging a core when
            // other participants are slow (oversubscribed). Long spin
            // window: per-cycle sim work is often sub-µs so a low
            // budget would trigger OS context switches every cycle.
            // ~100k iters ≈ 30–100 µs on modern CPUs — well over
            // typical per-cycle work.
            uint32_t spins = 0;
            while (generation.load(std::memory_order_acquire) == gen) {
                if (++spins > 100000) {
                    std::this_thread::yield();
                    spins = 0;
                }
            }
        }
    }
};

} // namespace harc_rt
