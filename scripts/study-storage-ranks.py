#!/usr/bin/env python3
"""Exact finite-sample sensitivity of the median of nearest-rank p99s.

The constructed population has independent 1 ms and 10 ms operations with
probabilities .99 and .01. This is a stress case at a distribution step.
It makes no claim about any physical device or the true null distribution.
"""

from fractions import Fraction
from math import comb, isclose


def slow_p99(n: int) -> Fraction:
    """P(X > floor(n / 100)) for X ~ Binomial(n, 1/100)."""
    if n < 100:
        raise ValueError("DARCBench withholds p99 below 100 operations")
    fast = sum(comb(n, i) * 99 ** (n - i) for i in range(n // 100 + 1))
    return 1 - Fraction(fast, 100**n)


def slow_median(p: Fraction, repetitions: int) -> Fraction:
    """For an odd sample, at least half rounded up must be slow."""
    if repetitions < 1 or repetitions % 2 == 0:
        raise ValueError("an odd, positive repetition count is required")
    return sum(
        comb(repetitions, i) * p**i * (1 - p) ** (repetitions - i)
        for i in range(repetitions // 2 + 1, repetitions + 1)
    )


def main() -> None:
    print("operations,rank,positions_above,p_slow,p_median5,p_median7,p_median11")
    for n in (100, 199, 200, 299, 300, 399, 400, 999, 1000):
        p = slow_p99(n)
        cells = (p, *(slow_median(p, r) for r in (5, 7, 11)))
        print(n, n - n // 100, n // 100, *(f"{float(x):.8f}" for x in cells), sep=",")
    lower = slow_median(slow_p99(199), 5)
    higher = slow_median(slow_p99(200), 5)
    if not (isclose(float(lower), 0.6697552, abs_tol=1e-7)
            and isclose(float(higher), 0.1952700, abs_tol=1e-7)):
        raise ArithmeticError("unexpected rank probabilities")
    # Two complete cycles. The opening cycle has 200 operations per repetition
    # and the closing cycle has 199. The other 32 metrics hold steady.
    print(f"P(1 ms -> 10 ms) = {float((1 - higher) * lower):.8f}")
    print(f"P(10 ms -> 1 ms) = {float(higher * (1 - lower)):.8f}")
    print(f"Retention for a 10-fold increase in one latency = {0.1**(1/33):.8f}")


if __name__ == "__main__":
    main()
