# `portfolio_optimization/` — risk parity / mean-variance / max-Sharpe / Black-Litterman

Standalone, dependency-light math package for turning a set of historical
return series into a weight vector. It knows nothing about this
repository's own domain objects (`strategy_instance`, trading-pair
`Symbol`, exchange accounts, …) — see "Input/output contract" below. It
produces **a number**, not advice: read `STANDARD_DISCLAIMER` (reproduced
in full at the bottom of this document) before wiring its output into
anything that moves real capital.

Public entry point: `portfolio_optimization.optimize_portfolio()`
(`api.py`). Everything else in this package can be used directly for
finer control, but `optimize_portfolio()` is the one normal callers
should reach for.

---

## 1. The four methods

### 1.1 Risk Parity / Risk Budgeting (`risk_parity.py`, `method="risk_parity"`)

**Idea**: choose weights so every candidate contributes an equal (or a
caller-chosen, unequal) *share of total portfolio risk* (volatility),
rather than an equal share of capital. Formally, for weights `w` and
covariance `Σ`, candidate `i`'s risk contribution is
`RC_i = w_i·(Σw)_i / sqrt(w'Σw)`; risk parity finds `w` such that
`RC_i = b_i · σ_p` for every `i`, where `b_i` is `i`'s risk budget
(defaults to `1/N`, i.e. classic equal-risk-contribution).

**How it's solved**: Cyclical Coordinate Descent (Griveau-Billion,
Richard & Roncalli 2013) on the equivalent convex problem
`minimize_{x>0} 0.5·x'Σx − Σ_i b_i·log(x_i)`. Pure linear algebra, no
scipy/cvxpy dependency, guaranteed convergence because the objective is
strictly convex.

**Uses only the covariance matrix** — no expected returns at all. That
is its main qualitative advantage over the other three methods: it
sidesteps the expected-return estimation problem entirely.

**When to reach for it**: you trust (or are willing to rely on) relative
volatility/co-movement relationships between candidates, but have no
reliable (or no) view on which candidate will outperform. Always
long-only by construction — there is no "allow shorting" variant.

### 1.2 Mean-Variance / Markowitz (`mean_variance.py`, `method="min_variance"` or `"target_return"`)

Two related sub-modes, both minimizing `w'Σw` subject to `sum(w) = total`:

* **`min_variance`**: no return target — the single global
  minimum-variance point. Does not use expected returns, so (like risk
  parity) it is not exposed to the estimation-error problem below.
* **`target_return`**: adds the constraint `μ'w = target_return` — the
  minimum-variance portfolio that still hits a *required* expected
  return. This sub-mode **does** need `μ` (expected returns) and inherits
  the warning in §2.

**When to reach for `min_variance`**: you want the lowest-risk point on
the frontier and don't need/trust a return target.
**When to reach for `target_return`**: you have a return target you are
willing to defend, understanding that the "best" way to defend `μ` is
usually Black-Litterman (§1.4) rather than a raw historical sample mean.

### 1.3 Maximum Sharpe Ratio (`max_sharpe.py`, `method="max_sharpe"`)

Maximizes `(μ'w − risk_free) / sqrt(w'Σw)` — the classic tangency
portfolio. Needs **both** `μ` and `Σ`, and is a *ratio* of two
noisy-ish quantities, which the module's own docstring says explicitly
can make it even less stable in practice than a fixed-target-return
mean-variance point, despite "maximize risk-adjusted return" sounding
like a stronger property than it is out-of-sample.

**When to reach for it**: you want the single portfolio with the best
historical risk-adjusted return and are prepared to treat the result
with at least as much skepticism as mean-variance's target-return mode,
not less.

### 1.4 Black-Litterman (`black_litterman.py`, `method="black_litterman"`)

Does not estimate `μ` from a historical sample mean at all. Instead:

1. **Reverse-optimizes** an *implied equilibrium* return vector `Π` from
   a reference ("market") portfolio `w_mkt`: `Π = δ·Σ·w_mkt` — "what
   returns would have to be true for this reference portfolio to already
   be mean-variance optimal".
2. Optionally blends `Π` with explicit, caller-supplied **views**
   (`bl_views`: each is `{"assets": {id: exposure, ...}, "q": expected_return,
   "confidence": optional}`) into a posterior `(μ_bl, Σ_bl)` using the
   He & Litterman (1999) formulation.
3. Hands `(μ_bl, Σ_bl)` to `target_return_weights` (if `target_return` is
   given) or `max_sharpe_weights` (otherwise) for the final weights.
4. With **no views**, the module skips 2–3 and returns `w_mkt` itself
   (rescaled) directly — mathematically the same answer the reverse-
   optimization identity guarantees anyway, without compounding solver
   error for nothing.

**When to reach for it**: you have (or can defend) a reference portfolio
and optionally one or more specific, confidence-weighted views, and want
those views blended with a market-implied prior instead of overwriting
the prior entirely with a raw historical mean.

---

## 2. Known limitations — read before using

### 2.1 Estimation-error sensitivity (mean-variance / max-Sharpe / Black-Litterman)

> ⚠️ **Mean-variance (`target_return`), max-Sharpe, and Black-Litterman all
> need an expected-return estimate, and the classic finding in the
> literature ("Markowitz optimization is an error-maximizing machine",
> paraphrasing Michaud 1989) is that these methods are extremely
> sensitive to small changes in that estimate.** A historical sample
> mean of returns is a famously high-variance, low-information estimator
> of *future* expected return — its standard error shrinks only with
> `sqrt(T)`, and typical return volatility dwarfs typical mean return, so
> tiny differences in estimated returns between candidates can flip the
> optimizer into extreme, unstable corner solutions. **Nothing in this
> package corrects that for `target_return`/`max_sharpe`** — it is a
> property of the objective itself, not a bug to be fixed. `min_variance`
> and `risk_parity` sidestep it by never using `μ` at all; prefer one of
> those, or Black-Litterman, over feeding a raw historical sample mean
> into `target_return`/`max_sharpe` whenever you can.

### 2.2 Black-Litterman's additional limitation: views/confidence are a subjective assumption source

> ⚠️ **Black-Litterman is more dependent on subjective judgment than
> plain mean-variance, not less.** It is sometimes mis-described as
> "fixing" mean-variance's instability; what it actually does is replace
> one unreliable input (the historical sample mean) with a different
> combination of inputs that are just as capable of being wrong: the
> reference-portfolio weights that determine `Π`, the risk-aversion
> scalar `δ`, `τ`, and — most importantly — the views (`P`, `Q`) and
> their confidences, all supplied by a human (or another model). A bad
> view held with high confidence can bias the result further from
> reasonable than a plain historical-mean mean-variance run would have.
> Additionally, **what "the market portfolio" should mean for your
> candidate set is itself ambiguous** here: for trading pairs, true
> float-adjusted market-cap weights are a defensible reference if you can
> source them (this package does not fetch market caps — you must supply
> `market_weights`); for strategy instances there usually *is* no
> analogous market portfolio at all — it's an internal allocation
> decision, not a traded asset class, so equal-weight/trailing-AUM/current-
> allocation substitutes are all defensible-but-arbitrary, with no
> theoretical backing the way a market-cap index has for public equities.
> `optimize_portfolio()` will not silently default `market_weights` for
> you precisely because of this — omitting it raises `ValueError`.

### 2.3 Other caveats worth knowing

* Covariance estimation has its own (milder) sample-size requirements —
  `stats.py` enforces a hard floor (`n_obs > n_assets`, and
  `n_obs >= MIN_OBSERVATIONS_ABSOLUTE = 5`) and warns when `n_obs` is
  below `RECOMMENDED_OBS_PER_ASSET = 10` observations per asset. These
  are refusal/warning thresholds, not proof of a good estimate above
  them.
* `shrinkage_intensity` (auto-selected from the sample's condition
  number when left as `None`) is a **simplified** diagonal-shrinkage
  estimator, not the full Ledoit-Wolf (2004) optimal estimator.
* `max_weight` (a per-candidate concentration cap) does nothing to fix
  the estimation-error sensitivity above — it only bounds how far any
  single candidate's weight can go.
* `risk_parity`'s `max_weight` cap is applied as a **post-hoc** projection
  after CCD converges — an approximation, not an exact solution to a
  capped risk-budgeting problem; a capped candidate's realized risk
  contribution will no longer exactly equal its budget (see
  `diagnostics["cap_applied"]`).
* The long-only numpy fallback for `target_return` is a **penalty-method**
  approximation that does not exactly satisfy the return constraint —
  check `diagnostics["return_gap"]`. The long-only numpy fallback for
  `max_sharpe` is an explicitly documented **heuristic**
  (clip-negative-then-renormalize on the unconstrained tangency
  solution), not an exact solution to the constrained problem — see
  §3 below and `qp_backend.solve_max_sharpe`'s docstring.
* `align_returns()` truncates every candidate to the most recent common
  window and assumes the caller has already time-aligned the series
  (same sampling calendar/index meaning "same period" across
  candidates) — it has no timestamps to verify that itself. Misaligned
  input silently produces a meaningless covariance matrix.

---

## 3. Solver backends — the real, verified state of `SCIPY_AVAILABLE`

`qp_backend.py` tries `import scipy.optimize` lazily at call time inside
a `try/except ImportError` and sets a module-level `SCIPY_AVAILABLE`
flag from the result.

**Verified fact, not an assumption**: in both (a) the sandbox this
package was originally developed/tested in, and (b) the sandbox used to
write this README, `import scipy.optimize` was actually attempted and
**failed** with `ModuleNotFoundError: No module named 'scipy'`. So in
every environment this codebase has actually run in so far,
`SCIPY_AVAILABLE = False`, and every numeric result anyone has seen from
this package — including anything in `tests/` once tests exist (see §5)
— exercised only the **pure-numpy fallback path**, never the scipy path.

What that numpy fallback path means concretely, per method:

| Method (long-only) | scipy path (not run here) | numpy fallback (what actually ran) |
|---|---|---|
| `min_variance` | SLSQP, exact | projected gradient descent on the (capped) simplex — exact at convergence, iterative |
| `target_return` | SLSQP, exact | penalty-method projected gradient descent — **approximate**, check `return_gap` |
| `max_sharpe` | SLSQP, exact | clip-and-renormalize heuristic on the unconstrained tangency solution — **documented approximation, not an exact solve of the constrained problem** |
| `risk_parity` | n/a (never uses scipy) | Cyclical Coordinate Descent — exact at convergence either way |

**If you run this package somewhere with `scipy` actually importable**
(install the optional `portfolio-optimization-scipy` extra declared in
this repo's `pyproject.toml`, which pins `scipy>=1.11`): `SCIPY_AVAILABLE`
flips to `True` automatically, no code change needed, and
`min_variance`/`target_return`/`max_sharpe` with `long_only=True` switch
to SLSQP-based constrained optimization — generally more accurate for
`target_return`'s equality constraint and the one case
(`max_sharpe` long-only) where the numpy fallback is a heuristic rather
than an exact solve. **That scipy code path has never been numerically
exercised by anyone working on this project** — no sandbox involved so
far has had scipy importable. If you rely on it, re-run this package's
tests (see §5) yourself in that environment before trusting it, exactly
like every other "not run in this sandbox" disclosure in this
repository's `DELIVERY_NOTES.md`.

No cvxpy, PyPortfolioOpt, or other third-party optimization package is
used or declared, for the same reason: unavailable in every sandbox this
package has been built/tested in, so no claim can be honestly made about
them.

---

## 4. Input/output contract

### `CandidateSeries` (`types.py`)

```python
@dataclass(frozen=True, slots=True)
class CandidateSeries:
    id: str                    # opaque, caller-defined (e.g. a strategy_instance id,
                                # or a trading-pair canonical key)
    returns: Sequence[float]   # periodic returns, NOT prices; oldest -> newest;
                                # all finite (NaN/inf rejected by align_returns)
```

This package attaches no meaning to `id` beyond using it as a dict key in
the output weights — deciding whether `id` names a strategy instance, a
trading pair, or anything else is entirely the caller's job.

### `OptimizationResult` (`types.py`)

```python
@dataclass(frozen=True, slots=True)
class OptimizationResult:
    method: str                # "risk_parity" | "min_variance" | "target_return"
                                # | "max_sharpe" | "black_litterman"
    weights: dict[str, float]  # {candidate_id: weight}; sums to total_weight
    total_weight: float        # what the weights were normalized to (default 1.0)
    diagnostics: dict          # solver internals: iteration counts, convergence
                                # flags, condition numbers, which backend solved
                                # a QP, shrinkage intensity used, etc.
    warnings: list[str]        # data-quality/numerical caveats for THIS call —
                                # an empty list does NOT mean the result is reliable,
                                # only that no built-in heuristic fired
    disclaimer: str            # always STANDARD_DISCLAIMER (see §6)
```

This package never touches money — `weights`/`total_weight` are
dimensionless; the caller multiplies by an actual capital amount or
leverage budget.

### Entry point signature

`optimize_portfolio(candidates, method, total_weight=1.0, max_weight=None,
shrinkage_intensity=None, risk_budgets=None, risk_free=0.0,
target_return=None, long_only=True, market_weights=None,
bl_risk_aversion=2.5, bl_tau=0.05, bl_views=None) -> OptimizationResult`

See `api.py`'s docstring for the full per-argument reference (which
arguments apply to which `method`, and the exact `bl_views` dict shape).
It raises `ValueError`/`stats.InsufficientDataError` rather than
returning silently-unreliable weights when inputs are invalid or history
is too short — see §2.3.

---

## 5. Test coverage — honest current state

`portfolio_optimization/tests/` now contains six real, on-disk pytest files
(not an empty directory): `test_risk_parity.py`, `test_mean_variance.py`,
`test_max_sharpe.py`, `test_black_litterman.py`,
`test_stats_and_constraints.py`, and `test_api_integration.py` — 91
distinct test functions (97 once `pytest.mark.parametrize` cases are
expanded). Coverage, per file:

* `test_risk_parity.py` — equal weight for uncorrelated equal-variance
  assets, lower weight for higher-variance assets, unequal risk budgets,
  `max_weight` both non-binding and binding, an infeasible `max_weight`
  raising `ValueError` instead of returning a bad result, and input
  validation (non-square covariance, non-positive variance/budgets).
* `test_mean_variance.py` — `min_variance` matching the closed-form
  inverse-variance solution on a diagonal covariance (both unconstrained
  and long-only), negative correlation producing lower portfolio variance
  than positive correlation, `target_return` hitting the target exactly
  (unconstrained) and within a documented tolerance (long-only numpy
  fallback, via `diagnostics["return_gap"]`), the degenerate-constant-mean
  error path, and `long_only` actually clipping a short position the
  unconstrained solve would otherwise take.
* `test_max_sharpe.py` — higher-expected-return assets getting more
  weight under equal variance, the optimized portfolio's Sharpe ratio
  dominating both equal-weight and every single-asset Sharpe ratio, the
  long-only near-zero weight on a negative-return asset, and the
  degenerate-unconstrained-solution guard (both the long-only
  equal-weight fallback and the non-long-only `ValueError`).
* `test_black_litterman.py` — the no-views degenerate case returning
  `market_weights` directly, bullish/bearish/relative views shifting the
  posterior in the expected direction and magnitude relative to the
  prior, confidence controlling how far the posterior moves toward the
  view, and input validation (shape mismatches, `tau<=0`, out-of-range
  confidences, `P`/`Q` supplied without the other).
* `test_stats_and_constraints.py` — `align_returns`' most-recent-common-
  window truncation (2 and 3 candidates of differing lengths), its
  rejections (too few candidates, duplicate ids, empty series, NaN/inf
  values), `validate_sample_size`'s hard floor and recommended-floor
  warning, and `constraints.py`'s `project_simplex` /
  `project_capped_simplex` / `clip_and_renormalize` across normal,
  boundary, and infeasible-cap inputs — including a test that documents
  `clip_and_renormalize` is a cheap heuristic whose post-rescale weights
  can exceed `max_weight` (consistent with its own docstring), not an
  exact capped projection.
* `test_api_integration.py` — `optimize_portfolio()` dispatching all five
  methods and returning weights that sum to `total_weight`, the
  disclaimer always being `STANDARD_DISCLAIMER` (including when warnings
  fire and on the Black-Litterman no-views shortcut), and error handling
  for too few candidates, missing `target_return`/`market_weights`,
  incomplete `risk_budgets`/`market_weights` dicts, too little history
  (`InsufficientDataError`), and an ill-conditioned/near-duplicate
  covariance being mitigated via automatic shrinkage rather than raising
  or silently returning an unstable result.

**How this was verified — and how it was not, stated plainly so neither
gets overstated:**

* **Not run with a real `pytest` process.** Exactly the same sandbox
  limitation disclosed throughout this project (root `DELIVERY_NOTES.md`
  §3f) applies here: this delivery sandbox's Python tool blocks `sys.path`
  mutation outright (confirmed by actually attempting it and getting a
  `PermissionError`, not assumed), so a plain `import portfolio_optimization`
  cannot be made to resolve from this sandbox's tool, and no `pytest`
  binary was invoked against these files in this sandbox. Also note this
  repository's `pyproject.toml` sets `[tool.pytest.ini_options]
  testpaths = ["tests"]` (the top-level dir) — even once you can run
  `pytest`, a bare `pytest` from the repo root will **not** discover
  `portfolio_optimization/tests/` on its own; run
  `pytest portfolio_optimization/tests -v` explicitly (or add this path to
  `testpaths`, which is outside this package and was not changed here).
* **What *was* actually done, for real, to verify these assertions
  (not merely syntax-checked):** every module in this package —
  `types.py`, `constraints.py`, `stats.py`, `risk_parity.py`,
  `qp_backend.py`, `mean_variance.py`, `max_sharpe.py`,
  `black_litterman.py`, `api.py` — was read from disk, had its
  `from portfolio_optimization...` import lines stripped (the same
  "strip cross-package imports, `exec()` the real source" escape hatch
  this project's other test files already document and use), and all
  nine were `exec()`'d together, in dependency order, into one shared,
  standalone namespace with no project imports; each module's own
  functions were additionally exposed under its own module name (so a
  later module's `qp_backend.solve_min_variance(...)`-style call resolves
  exactly as it does at real import time). Then **each of the six test
  files above was itself read from disk, had the same import lines
  stripped, and was `exec()`'d against that namespace with a small
  `pytest`-compatible shim supplying `pytest.raises(...)` and
  `pytest.mark.parametrize(...)`** — every one of its `Test*` classes was
  instantiated and every `test_*` method (each parametrized case
  included) was actually called as a Python function against the real,
  character-for-character-identical algorithm code, exercising the exact
  assertions and `pytest.raises(...)` blocks written in the files that
  ship in this directory. All 97 resulting test invocations passed. This
  is materially stronger evidence than "the assertions were re-derived by
  hand in a scratch script" (the previous standard this project used for
  numeric verification before any test files existed) because it ran the
  literal committed test-file source, not a paraphrase of it — but it is
  still **not** the same as a real `pytest` run: no `pytest` collection,
  fixture, or CLI/reporting machinery was involved, and only `ValueError`/
  `InsufficientDataError` exception matching was reproduced by the shim,
  not pytest's actual assertion-rewriting introspection.
* **Conclusion**: treat the numeric logic in these six files as verified
  against this package's real source, but treat "ran under pytest" as
  **not yet true** for this codebase — confirm it yourself by running
  `pytest portfolio_optimization/tests -v` in a normal dev environment
  before relying on these tests in, e.g., CI.

---

## 6. Dependencies

This package added **no new third-party dependency**. It uses only
`numpy` (already declared in `pyproject.toml`'s core `dependencies`) plus
the Python standard library. `pyproject.toml` already declares an
*optional* `portfolio-optimization-scipy` extra (`scipy>=1.11`) for the
scipy-backed solver path described in §3 — that declaration predates this
README and needs no further change; it is listed here only so a reader
of this file does not have to go find it separately.

---

## 7. Integration suggestions (not implemented here — suggestions only)

This package is domain-agnostic by design (§4), so wiring it into this
repository's actual concepts is deliberately left to the caller. Two
candidate uses, described but **not built** in this pass:

### 7.1 Multi-strategy capital allocation

If/when this repository has a `strategy_instance` concept with its own
historical PnL or NAV series (see `strategy/MULTI_STRATEGY_DESIGN.md` for
what currently exists), each strategy instance's periodic returns
(computed by the caller from its NAV series, *not* raw PnL) could become
one `CandidateSeries(id=strategy_instance_id, returns=...)`. The
resulting weights, multiplied by total deployable capital, would be a
candidate *input* to a capital-allocation decision across strategy
instances — subject to:
* whatever minimum/maximum notional constraints the allocation layer
  already enforces (see `strategy/MULTI_STRATEGY_DESIGN.md` for the
  actual, as-implemented allocation-limit mechanism — do not assume this
  package's `max_weight` is a substitute for it; they operate at
  different layers and should both be enforced independently),
* re-running periodically as strategies accrue more return history (and
  re-reading `warnings`/`diagnostics` every single time, not just once),
* treating `risk_parity` or `black_litterman` (with a deliberately chosen
  reference allocation, not the equal-weight default) as the more
  defensible starting points per §2.2, since "the market portfolio of
  strategy instances" has no natural analogue.

### 7.2 Intra-strategy weighting across trading pairs

A strategy that already selects a scored/ranked universe of pairs each
rebalance (e.g. `strategy/momentum_rotation_strategy.py`'s momentum
ranking) could replace an ad-hoc top-N-equal-weight or score-proportional
weighting step with a call to `optimize_portfolio()` — each candidate
pair's historical returns as a `CandidateSeries`, `method="risk_parity"`
or `"min_variance"` being the more defensible choices for an
intra-strategy sizing step (no need to introduce a second,
pair-level expected-return estimate on top of whatever signal already
picked the universe). This is a suggestion only: no change was made to
`momentum_rotation_strategy.py` or any other strategy file in this pass.

---

## 8. Standard disclaimer

Every `OptimizationResult.disclaimer` is populated with this fixed text
(`api.STANDARD_DISCLAIMER`) — any UI or log line surfacing `weights` must
surface this too:

> This result is a mathematical calculation derived from historical
> statistical properties of the supplied return series (covariance/mean
> estimates and the chosen optimization method's first-order
> conditions). It is NOT investment advice, NOT a recommendation, and NOT
> a guarantee or prediction of future performance. Historical
> covariance/correlation relationships are well known to break down in
> exactly the conditions (market stress, regime shifts, crypto-specific
> liquidity/contagion events) where portfolio risk control matters most
> — do not treat this output as reliable under those conditions. Review
> every entry in `warnings` and `diagnostics` before acting on `weights`.
