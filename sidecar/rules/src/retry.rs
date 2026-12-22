//! Reconnect delays and token renewal.

#[cfg(verus_only)]
use vstd::arithmetic::power2::*;
use vstd::prelude::*;

verus! {

/// `base`, `2 * base`, `4 * base`, ... up to `max`, on unbounded integers.
pub open spec fn delay_spec(base: nat, max: nat, failures: nat) -> nat {
    if base * pow2(failures) < max { base * pow2(failures) } else { max }
}

/// The wait after `failures` earlier failures in a row, in the unit of `base` and `max`.
pub fn delay(base: u64, max: u64, failures: u32) -> (r: u64)
    ensures
        r == delay_spec(base as nat, max as nat, failures as nat),
{
    if base == 0 {
        assert(0 * pow2(failures as nat) == 0) by (nonlinear_arith);
        return 0;
    }
    let mut wait = base;
    let mut i: u32 = 0;
    proof {
        lemma2_to64();
    }
    while i < failures
        invariant
            i <= failures,
            base > 0,
            wait == base * pow2(i as nat),
            wait >= base,
        decreases failures - i,
    {
        proof {
            lemma_pow2_unfold((i + 1) as nat);
            assert(base * (2 * pow2(i as nat)) == 2 * (base * pow2(i as nat))) by (nonlinear_arith);
        }
        if wait >= max || wait > max - wait {
            proof {
                lemma_grows(base as nat, (i + 1) as nat, failures as nat);
            }
            return max;
        }
        wait = wait + wait;
        i += 1;
    }
    if wait < max { wait } else { max }
}

proof fn lemma_grows(base: nat, a: nat, b: nat)
    requires
        a <= b,
    ensures
        base * pow2(a) <= base * pow2(b),
{
    if a < b {
        lemma_pow2_strictly_increases(a, b);
    }
    assert(base * pow2(a) <= base * pow2(b)) by (nonlinear_arith)
        requires
            pow2(a) <= pow2(b),
    ;
}

/// Another failure never shortens the wait, the wait never passes `max`, and it is never
/// shorter than `base` (or `max`, if that is less), so reconnecting never becomes a busy loop.
pub proof fn lemma_delays_are_bounded_and_growing(base: nat, max: nat, a: nat, b: nat)
    requires
        a <= b,
    ensures
        delay_spec(base, max, a) <= delay_spec(base, max, b) <= max,
        delay_spec(base, max, 0) == if base < max { base } else { max },
        delay_spec(base, max, a) >= if base < max { base } else { max },
{
    lemma_grows(base, a, b);
    lemma_grows(base, 0, a);
    lemma2_to64();
}

/// Whether a token expiring at `expires_at` does so within `margin` seconds of `now`.
/// A token without an expiry never does.
pub fn expires_within(expires_at: Option<u64>, now: u64, margin: u64) -> (r: bool)
    ensures
        r == (expires_at is Some && expires_at->0 <= now + margin),
{
    match expires_at {
        Some(at) => at <= now || at - now <= margin,
        None => false,
    }
}

} // verus!
