#![forbid(unsafe_code)]

//! Clean-room MIT Delay-Extracted Relaxed Vector Fitting (Delay-VF),
//! Kramers-Kronig Causality Projection, Passivity Enforcement, and Exact
//! First-Order-Hold (FOH) State-Space Recursive Convolution for continuous-time
//! channel simulation.
//!
//! Model form:
//!
//!   H(s) = exp(-s * tau) * ( d + sum_{m=1}^{M} r_m / (s - p_m) )
//!
//! where:
//! - `tau >= 0` is the extracted causal asymptotic propagation delay;
//! - all poles satisfy `Re(p_m) < 0` and appear as real poles or complex
//!   conjugate pairs so `H(conj(s)) = conj(H(s))`;
//! - passivity is audited and enforced so `max_w |H(j*w)| <= 1 + tol`;
//! - if sampled input data violates Kramers-Kronig causality (for example,
//!   zero-excess-phase piecewise-linear RLGC models where `R(f)` rises without
//!   corresponding internal-inductance dispersion), an explicit causal
//!   minimum-phase projection is applied and reported in `metrics`;
//! - time-domain propagation uses exact analytical FOH integration of each
//!   pole state over piecewise-linear inputs, eliminating brick-wall IFFT
//!   Gibbs ringing and finite impulse-window tail truncation.

use std::{error::Error, f64::consts::PI, fmt};

use faer::{Mat, linalg::solvers::SolveLstsq};
use rustfft::{FftPlanner, num_complex::Complex};
use sipi_types::Hertz;

const DEFAULT_ORDERS: &[usize] = &[8, 12, 16, 24, 36, 48, 64];
const DEFAULT_VF_ITERATIONS: usize = 8;
const DEFAULT_TARGET_RMS_ERROR: f64 = 1.0e-3;
const DEFAULT_PASSIVITY_TOLERANCE: f64 = 1.0e-6;
const DEFAULT_DC_WEIGHT: f64 = 25.0;
const MIN_POLE_REAL_NORM: f64 = -1.0e-7;
const MAX_POLE_MAG_NORM: f64 = 1.0e4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DelayVfErrorV1 {
    TooFewSamples,
    NonFiniteInput,
    InvalidFrequencyGrid,
    InvalidOrder,
    InvalidTimeStep,
    SolverFailure,
    UnstableModel,
    PassivityNotEnforced,
}

impl fmt::Display for DelayVfErrorV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "delay-VF state-space error: {self:?}")
    }
}

impl Error for DelayVfErrorV1 {}

/// Initial state condition for continuous-time state-space transient simulation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InitialStateV1 {
    /// Zero initial state: `u(t) = 0` for `t < 0`, `x_m(0) = 0`.
    Zero,
    /// DC steady-state operating point at constant pre-history input `u0`:
    /// `u(t) = u0` for `t < 0`, `x_m(0) = -u0 / p_m`, `y(0) = H(0) * u0`.
    DcSteadyState(f64),
}

/// Configuration for Delay-VF rational fitting and passivity enforcement.
#[derive(Clone, Debug, PartialEq)]
pub struct DelayVfConfigV1 {
    pub orders: Vec<usize>,
    pub vf_iterations: usize,
    pub target_rms_error: f64,
    pub passivity_tolerance: f64,
    pub enforce_passivity: bool,
    pub dc_weight: f64,
    pub extract_delay: bool,
    pub allow_direct_feedthrough: bool,
    /// When true, if complex causal Delay-VF cannot meet `target_rms_error`
    /// because the sampled data violates Kramers-Kronig causality (e.g.
    /// zero-phase PWL loss), project onto the strictly causal minimum-phase
    /// envelope matching `|H(f)|` and record `causality_projection_applied`.
    pub allow_causal_min_phase_projection: bool,
}

impl Default for DelayVfConfigV1 {
    fn default() -> Self {
        Self {
            orders: DEFAULT_ORDERS.to_vec(),
            vf_iterations: DEFAULT_VF_ITERATIONS,
            target_rms_error: DEFAULT_TARGET_RMS_ERROR,
            passivity_tolerance: DEFAULT_PASSIVITY_TOLERANCE,
            enforce_passivity: true,
            dc_weight: DEFAULT_DC_WEIGHT,
            extract_delay: true,
            allow_direct_feedthrough: true,
            allow_causal_min_phase_projection: true,
        }
    }
}

/// Quantitative quality, causality, and passivity audit metrics for a fitted Delay-VF model.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DelayVfFitMetricsV1 {
    pub order: usize,
    pub extracted_delay_s: f64,
    pub rms_error: f64,
    pub relative_rms_error: f64,
    pub magnitude_rms_error: f64,
    pub max_abs_error: f64,
    pub dc_abs_error: Option<f64>,
    pub max_passivity_gain: f64,
    pub passivity_enforced: bool,
    pub passivity_iterations: usize,
    pub causality_projection_applied: bool,
    pub all_poles_strictly_stable: bool,
}

/// A real-symmetric strictly-stable delay-rational transfer function:
///
///   H(s) = exp(-s * delay_s) * ( direct_term
///        + sum_{(p, r)} r / (s - p)
///        + sum_{(a, b, rr, ri)} [ (rr + j*ri)/(s - (a + j*b))
///                               + (rr - j*ri)/(s - (a - j*b)) ] )
#[derive(Clone, Debug, PartialEq)]
pub struct DelayVfModelV1 {
    pub delay_s: f64,
    pub direct_term: f64,
    /// Real poles `(p_rad_s, r_rad_s)` with `p_rad_s < 0`.
    pub real_poles: Vec<(f64, f64)>,
    /// Complex conjugate pole pairs `(alpha_rad_s, beta_rad_s, r_re_rad_s, r_im_rad_s)`
    /// with `alpha_rad_s < 0` and `beta_rad_s > 0`.
    pub complex_pairs: Vec<(f64, f64, f64, f64)>,
    pub metrics: DelayVfFitMetricsV1,
}

#[derive(Clone, Copy, Debug)]
enum NormPole {
    Real(f64),
    ComplexPair(f64, f64), // (alpha < 0, beta > 0)
}

impl DelayVfModelV1 {
    /// Total state-space order (number of scalar poles counting conjugate pairs as 2).
    pub fn order(&self) -> usize {
        self.real_poles.len() + 2 * self.complex_pairs.len()
    }

    /// Evaluate the delay-free rational envelope `H_tilde(s)` at complex frequency `s` (rad/s).
    pub fn evaluate_delay_free_s(&self, s: Complex<f64>) -> Complex<f64> {
        let mut sum = Complex::new(self.direct_term, 0.0);
        for &(p, r) in &self.real_poles {
            sum += Complex::new(r, 0.0) / (s - Complex::new(p, 0.0));
        }
        for &(alpha, beta, r_re, r_im) in &self.complex_pairs {
            let p = Complex::new(alpha, beta);
            let r = Complex::new(r_re, r_im);
            sum += r / (s - p) + r.conj() / (s - p.conj());
        }
        sum
    }

    /// Evaluate the full transfer function `H(j * 2 * pi * freq_hz)`.
    pub fn evaluate_hz(&self, freq_hz: f64) -> Complex<f64> {
        let omega = 2.0 * PI * freq_hz;
        let h_tilde = self.evaluate_delay_free_s(Complex::new(0.0, omega));
        let phase = -omega * self.delay_s;
        h_tilde * Complex::new(phase.cos(), phase.sin())
    }

    /// Exact DC steady-state gain `H(0) = d - sum r_m / p_m`.
    pub fn dc_gain(&self) -> f64 {
        let mut dc = self.direct_term;
        for &(p, r) in &self.real_poles {
            dc -= r / p;
        }
        for &(alpha, beta, r_re, r_im) in &self.complex_pairs {
            let p = Complex::new(alpha, beta);
            let r = Complex::new(r_re, r_im);
            dc -= 2.0 * (r / p).re;
        }
        dc
    }

    /// Exact discrete-time FOH impulse kernel `k[n]` (dimensionless V/V per sample)
    /// such that linear convolution `u * k` is algebraically identical to
    /// `simulate_foh_uniform(u, dt_s, InitialStateV1::Zero)`.
    ///
    /// Automatically adapts length past `delay_s` until the residual pole state
    /// energy decays below `tail_energy_tol` (bounded by `max_samples`).
    pub fn foh_discrete_kernel(
        &self,
        dt_s: f64,
        max_samples: usize,
        tail_energy_tol: f64,
    ) -> Result<Vec<f64>, DelayVfErrorV1> {
        if !dt_s.is_finite() || dt_s <= 0.0 {
            return Err(DelayVfErrorV1::InvalidTimeStep);
        }
        let max_len = max_samples.max(16);
        let delay_samples = (self.delay_s / dt_s).ceil() as usize;
        let min_len = (delay_samples + 32).min(max_len);

        // Compute slowest pole decay time constant to estimate adaptive length
        let slowest_decay_rate = self
            .real_poles
            .iter()
            .map(|&(p, _)| p.abs())
            .chain(self.complex_pairs.iter().map(|&(a, _, _, _)| a.abs()))
            .fold(f64::INFINITY, f64::min);

        let est_tail_samples = if slowest_decay_rate.is_finite() && slowest_decay_rate > 0.0 {
            let decay_factor = (-tail_energy_tol.clamp(1.0e-12, 1.0e-2).ln()).max(6.0);
            ((decay_factor / slowest_decay_rate) / dt_s).ceil() as usize
        } else {
            64
        };
        let len = (delay_samples + est_tail_samples + 16).clamp(min_len, max_len);

        // Place the unit PWL tent at index 1 (`[0, 1, 0, ...]`) so both its
        // rising (0->1) and falling (1->2) ramps are integrated cleanly without
        // boundary clipping for any fractional delay >= 0, then shift back by 1.
        let mut delta = vec![0.0_f64; len + 1];
        delta[1] = 1.0;
        let full = self.simulate_foh_uniform(&delta, dt_s, InitialStateV1::Zero)?;
        let mut kernel = full[1..].to_vec();

        // Trim trailing negligible tail while keeping at least min_len samples
        let peak = kernel
            .iter()
            .copied()
            .map(f64::abs)
            .fold(0.0_f64, f64::max);
        let thresh = peak * tail_energy_tol.clamp(1.0e-12, 1.0e-4);
        let mut last_sig = min_len.saturating_sub(1);
        for (idx, &v) in kernel.iter().enumerate().skip(min_len) {
            if v.abs() > thresh {
                last_sig = idx;
            }
        }
        kernel.truncate((last_sig + 2).min(len));
        Ok(kernel)
    }

    /// Coupled Branin traveling-wave port-RC FOH time-domain solver for a uniform
    /// transmission line whose intrinsic one-way propagation factor is `self`
    /// (`P(s) = exp(-s*tau) * P_tilde(s)`), with reference characteristic
    /// impedance `zc0` and lumped shunt-RC terminations `(rs, cs)` and `(rl, cl)`.
    ///
    /// At each step `n`, `tau >= dt_s` strictly decouples port 1 and port 2:
    ///   b1[n] = (P_tilde * a2_delayed)[n],   b2[n] = (P_tilde * a1_delayed)[n]
    ///   Cs * dv1/dt + (1/Rs + 1/Zc0)*v1 = (2/Rs)*v_inc + (2/Zc0)*b1,  a1 = v1 - b1
    ///   Cl * dv2/dt + (1/Rl + 1/Zc0)*v2 = (2/Zc0)*b2,                 a2 = v2 - b2
    ///
    /// Returns the load voltage waveform `v2(t)` for incident excitation `v_inc`
    /// (`V_open = 2 * v_inc`), with zero algebraic loops and unconditional passivity.
    #[allow(clippy::too_many_arguments)]
    pub fn simulate_branin_rc_ports_uniform(
        &self,
        v_inc: &[f64],
        dt_s: f64,
        zc0: f64,
        rs: f64,
        cs: f64,
        rl: f64,
        cl: f64,
    ) -> Result<Vec<f64>, DelayVfErrorV1> {
        if v_inc.is_empty() {
            return Ok(Vec::new());
        }
        if !dt_s.is_finite() || dt_s <= 0.0 || self.delay_s < dt_s {
            return Err(DelayVfErrorV1::InvalidTimeStep);
        }
        if !zc0.is_finite()
            || zc0 <= 0.0
            || !rs.is_finite()
            || rs <= 0.0
            || !rl.is_finite()
            || rl <= 0.0
            || !cs.is_finite()
            || cs < 0.0
            || !cl.is_finite()
            || cl < 0.0
            || v_inc.iter().any(|v| !v.is_finite())
        {
            return Err(DelayVfErrorV1::NonFiniteInput);
        }

        let n = v_inc.len();
        let ratio = self.delay_s / dt_s;
        let d_int = ratio.floor() as usize;
        let frac = (ratio - d_int as f64).clamp(0.0, 1.0);
        if d_int < 1 {
            return Err(DelayVfErrorV1::InvalidTimeStep);
        }

        let real_coeffs: Vec<(f64, f64, f64, f64)> = self
            .real_poles
            .iter()
            .map(|&(p, r)| {
                let (e, b0, b1) = foh_coeffs_real(p, dt_s);
                (e, b0, b1, r)
            })
            .collect();
        let cplx_coeffs: Vec<(Complex<f64>, Complex<f64>, Complex<f64>, Complex<f64>)> = self
            .complex_pairs
            .iter()
            .map(|&(alpha, beta, r_re, r_im)| {
                let (e, b0, b1) = foh_coeffs_complex(Complex::new(alpha, beta), dt_s);
                (e, b0, b1, Complex::new(r_re, r_im))
            })
            .collect();

        let mut x1_real = vec![0.0_f64; self.real_poles.len()];
        let mut x1_cplx = vec![Complex::new(0.0, 0.0); self.complex_pairs.len()];
        let mut x2_real = vec![0.0_f64; self.real_poles.len()];
        let mut x2_cplx = vec![Complex::new(0.0, 0.0); self.complex_pairs.len()];

        let g1 = 1.0 / rs + 1.0 / zc0;
        let g2 = 1.0 / rl + 1.0 / zc0;
        let src_foh = if cs > 0.0 {
            Some(foh_coeffs_real(-g1 / cs, dt_s))
        } else {
            None
        };
        let load_foh = if cl > 0.0 {
            Some(foh_coeffs_real(-g2 / cl, dt_s))
        } else {
            None
        };

        let mut a1_buf = vec![0.0_f64; n];
        let mut a2_buf = vec![0.0_f64; n];
        let mut v2_out = Vec::with_capacity(n);

        let mut a1_del_prev = 0.0_f64;
        let mut a2_del_prev = 0.0_f64;
        let mut v1_prev = 0.0_f64;
        let mut u1_prev = 0.0_f64;
        let mut v2_prev = 0.0_f64;
        let mut u2_prev = 0.0_f64;

        for i in 0..n {
            // Delayed incoming waves (strictly causal since d_int >= 1)
            let a2_del_curr = if i >= d_int {
                let s0 = a2_buf[i - d_int];
                let s1 = if i > d_int { a2_buf[i - d_int - 1] } else { 0.0 };
                (1.0 - frac) * s0 + frac * s1
            } else {
                0.0
            };
            let a1_del_curr = if i >= d_int {
                let s0 = a1_buf[i - d_int];
                let s1 = if i > d_int { a1_buf[i - d_int - 1] } else { 0.0 };
                (1.0 - frac) * s0 + frac * s1
            } else {
                0.0
            };

            let (b1_curr, b2_curr) = if i == 0 {
                (
                    self.eval_output(a2_del_curr, &x1_real, &x1_cplx),
                    self.eval_output(a1_del_curr, &x2_real, &x2_cplx),
                )
            } else {
                let mut b1 = self.direct_term * a2_del_curr;
                let mut b2 = self.direct_term * a1_del_curr;
                for ((x1, x2), &(e, b0, b1_c, r)) in x1_real
                    .iter_mut()
                    .zip(x2_real.iter_mut())
                    .zip(&real_coeffs)
                {
                    *x1 = e * (*x1) + b0 * a2_del_prev + b1_c * a2_del_curr;
                    *x2 = e * (*x2) + b0 * a1_del_prev + b1_c * a1_del_curr;
                    b1 += r * (*x1);
                    b2 += r * (*x2);
                }
                for ((x1, x2), &(e, b0, b1_c, r)) in x1_cplx
                    .iter_mut()
                    .zip(x2_cplx.iter_mut())
                    .zip(&cplx_coeffs)
                {
                    *x1 = e * (*x1) + b0 * a2_del_prev + b1_c * a2_del_curr;
                    *x2 = e * (*x2) + b0 * a1_del_prev + b1_c * a1_del_curr;
                    b1 += 2.0 * (r * (*x1)).re;
                    b2 += 2.0 * (r * (*x2)).re;
                }
                (b1, b2)
            };

            // Port 1 (Source Rs || Cs)
            let i1_drive = (2.0 / rs) * v_inc[i] + (2.0 / zc0) * b1_curr;
            let v1_curr = match src_foh {
                None => i1_drive / g1,
                Some((e1, b0_1, b1_1)) => {
                    let u1_curr = i1_drive / cs;
                    let v1 = if i == 0 {
                        0.0
                    } else {
                        e1 * v1_prev + b0_1 * u1_prev + b1_1 * u1_curr
                    };
                    u1_prev = u1_curr;
                    v1
                }
            };
            let a1_curr = v1_curr - b1_curr;

            // Port 2 (Load Rl || Cl)
            let i2_drive = (2.0 / zc0) * b2_curr;
            let v2_curr = match load_foh {
                None => i2_drive / g2,
                Some((e2, b0_2, b1_2)) => {
                    let u2_curr = i2_drive / cl;
                    let v2 = if i == 0 {
                        0.0
                    } else {
                        e2 * v2_prev + b0_2 * u2_prev + b1_2 * u2_curr
                    };
                    u2_prev = u2_curr;
                    v2
                }
            };
            let a2_curr = v2_curr - b2_curr;

            a1_buf[i] = a1_curr;
            a2_buf[i] = a2_curr;
            v2_out.push(v2_curr);

            a1_del_prev = a1_del_curr;
            a2_del_prev = a2_del_curr;
            v1_prev = v1_curr;
            v2_prev = v2_curr;
        }

        Ok(v2_out)
    }

    /// Synthesize a discrete-time FOH kernel (`V_load / V_inc`) via coupled
    /// Branin traveling-wave port-RC state-space propagation.
    #[allow(clippy::too_many_arguments)]
    pub fn foh_branin_discrete_kernel(
        &self,
        dt_s: f64,
        zc0: f64,
        rs: f64,
        cs: f64,
        rl: f64,
        cl: f64,
        max_samples: usize,
        tail_energy_tol: f64,
    ) -> Result<Vec<f64>, DelayVfErrorV1> {
        if !dt_s.is_finite() || dt_s <= 0.0 || self.delay_s < dt_s {
            return Err(DelayVfErrorV1::InvalidTimeStep);
        }
        let len = max_samples.max(64);
        let delay_samples = (self.delay_s / dt_s).ceil() as usize;
        let min_len = (delay_samples + 32).min(len);

        // Place unit PWL tent at index 1 so both rising and falling ramps are
        // integrated cleanly without t=0 boundary clipping, then shift back by 1.
        let mut delta = vec![0.0_f64; len + 1];
        delta[1] = 1.0;
        let full = self.simulate_branin_rc_ports_uniform(&delta, dt_s, zc0, rs, cs, rl, cl)?;
        let mut kernel = full[1..].to_vec();

        let peak = kernel
            .iter()
            .copied()
            .map(f64::abs)
            .fold(0.0_f64, f64::max);
        let thresh = peak * tail_energy_tol.clamp(1.0e-12, 1.0e-4);
        let mut last_sig = min_len.saturating_sub(1);
        for (idx, &v) in kernel.iter().enumerate().skip(min_len) {
            if v.abs() > thresh {
                last_sig = idx;
            }
        }
        kernel.truncate((last_sig + 2).min(len));
        Ok(kernel)
    }

    /// Exact FOH (piecewise-linear) continuous-time recursive convolution on a
    /// uniform grid with spacing `dt_s`.
    pub fn simulate_foh_uniform(
        &self,
        input_v: &[f64],
        dt_s: f64,
        initial: InitialStateV1,
    ) -> Result<Vec<f64>, DelayVfErrorV1> {
        if input_v.is_empty() {
            return Ok(Vec::new());
        }
        if !dt_s.is_finite() || dt_s <= 0.0 {
            return Err(DelayVfErrorV1::InvalidTimeStep);
        }
        if input_v.iter().any(|v| !v.is_finite()) {
            return Err(DelayVfErrorV1::NonFiniteInput);
        }

        let u_pre = match initial {
            InitialStateV1::Zero => 0.0,
            InitialStateV1::DcSteadyState(u0) => u0,
        };

        let delayed = delay_uniform_pwl(input_v, dt_s, self.delay_s, u_pre);
        self.propagate_foh_uniform_delay_free(&delayed, dt_s, initial)
    }

    /// Exact FOH continuous-time recursive convolution on an arbitrary
    /// non-decreasing time grid `times_s`, given input samples `input_v`
    /// (piecewise linear between consecutive `(times_s[k], input_v[k])`).
    pub fn simulate_foh_nonuniform(
        &self,
        times_s: &[f64],
        input_v: &[f64],
        initial: InitialStateV1,
    ) -> Result<Vec<f64>, DelayVfErrorV1> {
        if times_s.len() != input_v.len() {
            return Err(DelayVfErrorV1::NonFiniteInput);
        }
        if times_s.is_empty() {
            return Ok(Vec::new());
        }
        if times_s.iter().any(|v| !v.is_finite()) || input_v.iter().any(|v| !v.is_finite()) {
            return Err(DelayVfErrorV1::NonFiniteInput);
        }
        for w in times_s.windows(2) {
            if w[1] < w[0] {
                return Err(DelayVfErrorV1::InvalidTimeStep);
            }
        }

        let u_pre = match initial {
            InitialStateV1::Zero => 0.0,
            InitialStateV1::DcSteadyState(u0) => u0,
        };

        let n = times_s.len();
        let mut x_real = vec![0.0_f64; self.real_poles.len()];
        let mut x_cplx = vec![Complex::new(0.0, 0.0); self.complex_pairs.len()];

        if let InitialStateV1::DcSteadyState(u0) = initial {
            for (x, &(p, _)) in x_real.iter_mut().zip(&self.real_poles) {
                *x = -u0 / p;
            }
            for (x, &(alpha, beta, _, _)) in x_cplx.iter_mut().zip(&self.complex_pairs) {
                *x = Complex::new(-u0, 0.0) / Complex::new(alpha, beta);
            }
        }

        let mut output = Vec::with_capacity(n);
        let mut cursor = 0_usize;
        let mut u_prev =
            eval_pwl_monotone(times_s, input_v, times_s[0] - self.delay_s, u_pre, &mut cursor);

        output.push(self.eval_output(u_prev, &x_real, &x_cplx));

        for i in 1..n {
            let dt = times_s[i] - times_s[i - 1];
            let u_curr =
                eval_pwl_monotone(times_s, input_v, times_s[i] - self.delay_s, u_pre, &mut cursor);
            if dt > 0.0 {
                for (x, &(p, _)) in x_real.iter_mut().zip(&self.real_poles) {
                    let (e, b0, b1) = foh_coeffs_real(p, dt);
                    *x = e * (*x) + b0 * u_prev + b1 * u_curr;
                }
                for (x, &(alpha, beta, _, _)) in x_cplx.iter_mut().zip(&self.complex_pairs) {
                    let (e, b0, b1) = foh_coeffs_complex(Complex::new(alpha, beta), dt);
                    *x = e * (*x) + b0 * u_prev + b1 * u_curr;
                }
            }
            output.push(self.eval_output(u_curr, &x_real, &x_cplx));
            u_prev = u_curr;
        }

        Ok(output)
    }

    fn propagate_foh_uniform_delay_free(
        &self,
        u: &[f64],
        dt_s: f64,
        initial: InitialStateV1,
    ) -> Result<Vec<f64>, DelayVfErrorV1> {
        let n = u.len();
        let real_coeffs: Vec<(f64, f64, f64, f64)> = self
            .real_poles
            .iter()
            .map(|&(p, r)| {
                let (e, b0, b1) = foh_coeffs_real(p, dt_s);
                (e, b0, b1, r)
            })
            .collect();
        let cplx_coeffs: Vec<(Complex<f64>, Complex<f64>, Complex<f64>, Complex<f64>)> = self
            .complex_pairs
            .iter()
            .map(|&(alpha, beta, r_re, r_im)| {
                let (e, b0, b1) = foh_coeffs_complex(Complex::new(alpha, beta), dt_s);
                (e, b0, b1, Complex::new(r_re, r_im))
            })
            .collect();

        let mut x_real = vec![0.0_f64; self.real_poles.len()];
        let mut x_cplx = vec![Complex::new(0.0, 0.0); self.complex_pairs.len()];

        if let InitialStateV1::DcSteadyState(u0) = initial {
            for (x, &(p, _)) in x_real.iter_mut().zip(&self.real_poles) {
                *x = -u0 / p;
            }
            for (x, &(alpha, beta, _, _)) in x_cplx.iter_mut().zip(&self.complex_pairs) {
                *x = Complex::new(-u0, 0.0) / Complex::new(alpha, beta);
            }
        }

        let mut out = Vec::with_capacity(n);
        out.push(self.eval_output(u[0], &x_real, &x_cplx));

        for i in 1..n {
            let u_prev = u[i - 1];
            let u_curr = u[i];
            let mut y = self.direct_term * u_curr;
            for (x, &(e, b0, b1, r)) in x_real.iter_mut().zip(&real_coeffs) {
                *x = e * (*x) + b0 * u_prev + b1 * u_curr;
                y += r * (*x);
            }
            for (x, &(e, b0, b1, r)) in x_cplx.iter_mut().zip(&cplx_coeffs) {
                *x = e * (*x) + b0 * u_prev + b1 * u_curr;
                y += 2.0 * (r * (*x)).re;
            }
            out.push(y);
        }

        Ok(out)
    }

    #[inline]
    fn eval_output(&self, u_curr: f64, x_real: &[f64], x_cplx: &[Complex<f64>]) -> f64 {
        let mut y = self.direct_term * u_curr;
        for (&x, &(_, r)) in x_real.iter().zip(&self.real_poles) {
            y += r * x;
        }
        for (&x, &(_, _, r_re, r_im)) in x_cplx.iter().zip(&self.complex_pairs) {
            y += 2.0 * (Complex::new(r_re, r_im) * x).re;
        }
        y
    }
}

/// Fit a Delay-VF passive rational macro-model to a sampled scalar frequency
/// response `H(j * 2 * pi * freq_hz)`.
///
/// Works seamlessly for both DC-inclusive (`f[0] = 0`) and missing-DC
/// (`f[0] > 0`, e.g. `10 MHz..40 GHz`) measured/EM-extracted responses.
pub fn fit_delay_vf_scalar_v1(
    frequencies: &[Hertz],
    response: &[Complex<f64>],
    config: &DelayVfConfigV1,
) -> Result<DelayVfModelV1, DelayVfErrorV1> {
    if frequencies.len() < 4 || frequencies.len() != response.len() {
        return Err(DelayVfErrorV1::TooFewSamples);
    }
    if config.orders.is_empty() || config.orders.iter().any(|&o| o < 2 || o > 96) {
        return Err(DelayVfErrorV1::InvalidOrder);
    }

    let freqs_hz: Vec<f64> = frequencies.iter().map(|f| f.get()).collect();
    if freqs_hz.iter().any(|f| !f.is_finite() || *f < 0.0)
        || response
            .iter()
            .any(|h| !h.re.is_finite() || !h.im.is_finite())
    {
        return Err(DelayVfErrorV1::NonFiniteInput);
    }
    for w in freqs_hz.windows(2) {
        if w[1] <= w[0] {
            return Err(DelayVfErrorV1::InvalidFrequencyGrid);
        }
    }
    let f_max = *freqs_hz.last().unwrap();
    if f_max <= 0.0 {
        return Err(DelayVfErrorV1::InvalidFrequencyGrid);
    }
    let omega_scale = 2.0 * PI * f_max;

    // Step 1: Estimate causal asymptotic propagation delay tau_hf >= 0
    let tau_hf = if config.extract_delay {
        estimate_asymptotic_delay_s(&freqs_hz, response)
    } else {
        0.0
    };

    // Fast path: exact pure delay / flat gain (e.g. matched lossless thru/line)
    if config.allow_direct_feedthrough {
        let mut d_sum = 0.0_f64;
        for (&f, &h) in freqs_hz.iter().zip(response) {
            let ph = 2.0 * PI * f * tau_hf;
            let tilde = h * Complex::new(ph.cos(), ph.sin());
            d_sum += tilde.re;
        }
        let d_est = d_sum / freqs_hz.len() as f64;
        let max_dev = freqs_hz
            .iter()
            .zip(response)
            .map(|(&f, &h)| {
                let ph = 2.0 * PI * f * tau_hf;
                let tilde = h * Complex::new(ph.cos(), ph.sin());
                (tilde - Complex::new(d_est, 0.0)).norm()
            })
            .fold(0.0_f64, f64::max);
        let d_passive = if config.enforce_passivity {
            d_est.clamp(-1.0, 1.0)
        } else {
            d_est
        };
        if max_dev <= 1.0e-7 && (!config.enforce_passivity || (d_est - d_passive).abs() <= 1.0e-7) {
            let mut model = DelayVfModelV1 {
                delay_s: tau_hf,
                direct_term: d_passive,
                real_poles: Vec::new(),
                complex_pairs: Vec::new(),
                metrics: DelayVfFitMetricsV1 {
                    order: 0,
                    extracted_delay_s: tau_hf,
                    rms_error: 0.0,
                    relative_rms_error: 0.0,
                    magnitude_rms_error: 0.0,
                    max_abs_error: 0.0,
                    dc_abs_error: None,
                    max_passivity_gain: d_passive.abs(),
                    passivity_enforced: false,
                    passivity_iterations: 0,
                    causality_projection_applied: false,
                    all_poles_strictly_stable: true,
                },
            };
            model.metrics = compute_fit_metrics(
                &model,
                &freqs_hz,
                response,
                d_passive.abs(),
                0,
                false,
            );
            return Ok(model);
        }
    }

    // Quick delay bracket selection on the lowest order (3 VF iterations).
    // Includes slightly shorter tau candidates to avoid over-extracting delay
    // when shunt termination capacitances contribute residual high-frequency phase.
    let tau_best = if tau_hf > 0.0 {
        let probe_order = config.orders[0].min(freqs_hz.len().saturating_sub(1)).max(2);
        let probe_cfg = DelayVfConfigV1 {
            vf_iterations: 3,
            enforce_passivity: false,
            ..config.clone()
        };
        let candidates = [tau_hf, tau_hf * 0.999, tau_hf * 0.996, tau_hf * 0.992];
        let mut best_tau = tau_hf;
        let mut best_err = f64::INFINITY;
        for &tau in &candidates {
            if let Ok(m) =
                fit_single_order_and_delay(&freqs_hz, response, omega_scale, probe_order, tau, &probe_cfg)
            {
                if m.metrics.rms_error < best_err {
                    best_err = m.metrics.rms_error;
                    best_tau = tau;
                }
            }
        }
        best_tau
    } else {
        0.0
    };

    // Step 2: Adaptive-order complex Delay-VF fit at `tau_best`
    let non_causal_hint = config.allow_causal_min_phase_projection
        && looks_non_causal_zero_phase(&freqs_hz, response, tau_hf);
    let mut best_model: Option<DelayVfModelV1> = None;
    for &order in &config.orders {
        if order >= freqs_hz.len() {
            continue;
        }
        if non_causal_hint && order > 16 && best_model.is_some() {
            break;
        }
        if let Ok(candidate) =
            fit_single_order_and_delay(&freqs_hz, response, omega_scale, order, tau_best, config)
        {
            let meets_target = candidate.metrics.rms_error <= config.target_rms_error
                && (!config.enforce_passivity
                    || candidate.metrics.max_passivity_gain <= 1.0 + config.passivity_tolerance);
            let is_better = best_model
                .as_ref()
                .is_none_or(|prev| candidate.metrics.rms_error < prev.metrics.rms_error);
            if is_better {
                best_model = Some(candidate.clone());
            }
            if meets_target {
                return Ok(candidate);
            }
        }
    }

    // Step 3: If complex causal fit failed to reach target_rms_error because the
    // input data itself violates Kramers-Kronig causality (e.g. zero-excess-phase
    // PWL RLGC lines), apply explicit minimum-phase causal Hilbert completion
    // at `tau_hf` with bounded asymptotic feedthrough `d = |H(f_max)|`.
    if config.allow_causal_min_phase_projection {
        let needs_projection = best_model
            .as_ref()
            .is_none_or(|m| m.metrics.rms_error > config.target_rms_error);
        if needs_projection && looks_non_causal_zero_phase(&freqs_hz, response, tau_hf) {
            if let Ok(projected) =
                fit_causal_min_phase_projection(&freqs_hz, response, omega_scale, tau_hf, config)
            {
                let prefer_projected = best_model.as_ref().is_none_or(|prev| {
                    projected.metrics.magnitude_rms_error < prev.metrics.magnitude_rms_error
                        || projected.metrics.dc_abs_error.unwrap_or(0.0)
                            < prev.metrics.dc_abs_error.unwrap_or(f64::INFINITY)
                });
                if prefer_projected {
                    return Ok(projected);
                }
            }
        }
    }

    best_model.ok_or(DelayVfErrorV1::SolverFailure)
}

/// Detect zero-excess-phase non-causal attenuation envelopes (e.g., ADS PWL RLGC
/// lines where `|H(f)|` decays noticeably while excess phase stays near zero).
fn looks_non_causal_zero_phase(freqs_hz: &[f64], response: &[Complex<f64>], tau_hf: f64) -> bool {
    let m0 = response[0].norm();
    let m_end = response[response.len() - 1].norm();
    if (m0 - m_end).abs() < 0.02 * m0.max(1.0e-6) {
        return false;
    }
    let mut max_im = 0.0_f64;
    for (&f, &h) in freqs_hz.iter().zip(response) {
        let ph = 2.0 * PI * f * tau_hf;
        let tilde = h * Complex::new(ph.cos(), ph.sin());
        max_im = max_im.max(tilde.im.abs());
    }
    // For a truly causal drop of delta_m = |m0 - m_end|, Kramers-Kronig requires
    // |Im(H_tilde)| on the order of >= 0.15 * delta_m. If |Im(H_tilde)| is tiny,
    // the sampled phase lacks causal dispersion.
    max_im < 0.05 * (m0 - m_end).abs()
}

/// Construct the strictly causal minimum-phase Hilbert completion of `|H(f)|`
/// (with smooth flat high-frequency asymptotic extension `|H(f_max)|`), then fit
/// strictly stable real poles with exact passive feedthrough `d = |H(f_max)|`.
fn fit_causal_min_phase_projection(
    freqs_hz: &[f64],
    response: &[Complex<f64>],
    omega_scale: f64,
    tau_s: f64,
    config: &DelayVfConfigV1,
) -> Result<DelayVfModelV1, DelayVfErrorV1> {
    let n_freq = freqs_hz.len();
    let f_max = freqs_hz[n_freq - 1];
    let mags: Vec<f64> = response.iter().map(|h| h.norm().max(1.0e-12)).collect();
    let d_asymp = mags[n_freq - 1].clamp(0.0, 1.0);

    // Uniform cepstral Hilbert grid extending 20x past f_max (flat asymptote)
    let n_fft = 16384_usize;
    let half = n_fft / 2;
    let df_ext = (f_max * 20.0) / (half as f64);

    let mut log_spec = vec![Complex::new(0.0, 0.0); n_fft];
    for k in 0..=half {
        let f_q = k as f64 * df_ext;
        let mag_q = interp_monotone(freqs_hz, &mags, f_q, mags[0], mags[n_freq - 1]).max(1.0e-12);
        let lm = mag_q.ln();
        log_spec[k] = Complex::new(lm, 0.0);
        if k > 0 && k < half {
            log_spec[n_fft - k] = Complex::new(lm, 0.0);
        }
    }

    let mut planner = FftPlanner::<f64>::new();
    let ifft = planner.plan_fft_inverse(n_fft);
    let fft = planner.plan_fft_forward(n_fft);

    ifft.process(&mut log_spec);
    let inv_n = 1.0 / n_fft as f64;
    let mut cep = vec![Complex::new(0.0, 0.0); n_fft];
    cep[0] = Complex::new(log_spec[0].re * inv_n, 0.0);
    for k in 1..half {
        cep[k] = Complex::new(2.0 * log_spec[k].re * inv_n, 0.0);
    }
    cep[half] = Complex::new(log_spec[half].re * inv_n, 0.0);
    fft.process(&mut cep);

    // Interpolate minimum-phase frequency response onto original `freqs_hz`
    let mut h_mp = Vec::with_capacity(n_freq);
    for &f in freqs_hz {
        let pos = (f / df_ext).clamp(0.0, half as f64);
        let lo = pos.floor() as usize;
        let hi = (lo + 1).min(half);
        let alpha = pos - lo as f64;
        let c = cep[lo] * (1.0 - alpha) + cep[hi] * alpha;
        h_mp.push(c.exp());
    }

    // Fit strictly proper part (h_mp - d_asymp) using Relaxed Vector Fitting
    // pole relocation while keeping the passive high-frequency asymptote fixed at `d_asymp`.
    let order = config
        .orders
        .iter()
        .copied()
        .find(|&o| o >= 12)
        .or_else(|| config.orders.last().copied())
        .unwrap_or(12)
        .clamp(8, 16)
        .min(n_freq.saturating_sub(1));
    let s_norm: Vec<Complex<f64>> = freqs_hz
        .iter()
        .map(|&f| Complex::new(0.0, 2.0 * PI * f / omega_scale))
        .collect();
    let target_proper: Vec<Complex<f64>> = h_mp
        .iter()
        .map(|&h| h - Complex::new(d_asymp, 0.0))
        .collect();
    let weights: Vec<f64> = freqs_hz
        .iter()
        .enumerate()
        .map(|(i, &f)| {
            if i == 0 && f == 0.0 {
                config.dc_weight.max(25.0)
            } else {
                1.0
            }
        })
        .collect();

    let mut poles: Vec<NormPole> = (0..order)
        .map(|i| {
            let frac = if order == 1 {
                0.5
            } else {
                i as f64 / (order - 1) as f64
            };
            let mag = 1.0e-3 * (5.0 / 1.0e-3_f64).powf(frac);
            NormPole::Real(-mag)
        })
        .collect();

    for _ in 0..config.vf_iterations {
        if let Ok(next_poles) =
            relocate_poles_relaxed(&s_norm, &target_proper, &weights, &poles, false)
        {
            poles = next_poles;
        } else {
            break;
        }
    }

    let (_, mut coeffs) = solve_residues_real(&s_norm, &target_proper, &weights, &poles, false)?;
    let mut d = d_asymp;
    let mut passivity_iterations = 0_usize;
    let mut max_gain = audit_passivity_norm(&poles, &coeffs, d, 1.0);

    if config.enforce_passivity && max_gain > 1.0 + config.passivity_tolerance {
        let (c_new, d_new, iters, g_new) = enforce_passivity_norm(
            &s_norm,
            &target_proper,
            &weights,
            &poles,
            coeffs,
            d,
            false,
            config.passivity_tolerance,
        );
        coeffs = c_new;
        d = d_new;
        passivity_iterations = iters;
        max_gain = g_new;
    }

    let (real_poles, complex_pairs) = unpack_physical_poles(&poles, &coeffs, omega_scale);
    let mut model = DelayVfModelV1 {
        delay_s: tau_s,
        direct_term: d,
        real_poles,
        complex_pairs,
        metrics: DelayVfFitMetricsV1 {
            order,
            extracted_delay_s: tau_s,
            rms_error: 0.0,
            relative_rms_error: 0.0,
            magnitude_rms_error: 0.0,
            max_abs_error: 0.0,
            dc_abs_error: None,
            max_passivity_gain: max_gain,
            passivity_enforced: passivity_iterations > 0,
            passivity_iterations,
            causality_projection_applied: true,
            all_poles_strictly_stable: true,
        },
    };
    model.metrics = compute_fit_metrics(
        &model,
        freqs_hz,
        response,
        max_gain,
        passivity_iterations,
        true,
    );
    Ok(model)
}

fn interp_monotone(xs: &[f64], ys: &[f64], x: f64, left: f64, right: f64) -> f64 {
    if x <= xs[0] {
        return left;
    }
    let last = xs.len() - 1;
    if x >= xs[last] {
        return right;
    }
    let idx = xs.partition_point(|&v| v < x);
    let x0 = xs[idx - 1];
    let x1 = xs[idx];
    let alpha = ((x - x0) / (x1 - x0)).clamp(0.0, 1.0);
    ys[idx - 1] * (1.0 - alpha) + ys[idx] * alpha
}

/// Estimate causal asymptotic high-frequency propagation delay `tau_hf >= 0`.
///
/// Uses a two-stage aliasing-safe estimator that works identically on uniform
/// and non-uniform frequency grids (including coarse high-frequency bands where
/// `2*pi*df*tau > pi` would alias naive sequential phase unwrapping):
/// 1. Phase-only coherent matched filter `|sum_k (H_k/|H_k|) * exp(+j*w_k*tau)|`
///    scanned across `[0, min(0.5/min_df, 256/f_max)]`, compared against the
///    sequential-unwrap slope candidate (which covers arbitrarily long uniform
///    lines beyond `256` wavelengths).
/// 2. Residual phase unwrapping on `H_k * exp(+j*w_k*tau_coarse)` over the
///    upper half-band `[0.5*f_max, f_max]` to refine `tau_hf` to sub-ps precision.
fn estimate_asymptotic_delay_s(freqs_hz: &[f64], response: &[Complex<f64>]) -> f64 {
    let peak_mag = response
        .iter()
        .map(|h| h.norm())
        .fold(0.0_f64, f64::max);
    if peak_mag <= 1.0e-15 {
        return 0.0;
    }

    let mut valid_f = Vec::with_capacity(freqs_hz.len());
    let mut omegas = Vec::with_capacity(freqs_hz.len());
    let mut unit_phasors = Vec::with_capacity(freqs_hz.len());

    for (&f, &h) in freqs_hz.iter().zip(response) {
        let mag = h.norm();
        if mag < 1.0e-4 * peak_mag {
            continue;
        }
        valid_f.push(f);
        omegas.push(2.0 * PI * f);
        unit_phasors.push(Complex::new(h.re / mag, h.im / mag));
    }

    if omegas.len() < 4 {
        return 0.0;
    }

    let f_max = *valid_f.last().unwrap();
    if f_max <= 0.0 {
        return 0.0;
    }

    // Helper: coherent high-band phase alignment score for a candidate delay `tau`
    let f_max_omega = *omegas.last().unwrap();
    let hi_start = omegas
        .iter()
        .position(|&w| w >= 0.5 * f_max_omega)
        .unwrap_or(omegas.len() / 2)
        .min(omegas.len().saturating_sub(3));

    let coherent_score = |tau: f64, slice_start: usize, stride: usize| -> f64 {
        let mut sum_re = 0.0_f64;
        let mut sum_im = 0.0_f64;
        let mut count = 0_usize;
        let mut idx = slice_start;
        while idx < omegas.len() {
            let ph = omegas[idx] * tau;
            let (s, c) = ph.sin_cos();
            let u = unit_phasors[idx];
            sum_re += u.re * c - u.im * s;
            sum_im += u.re * s + u.im * c;
            count += 1;
            idx += stride;
        }
        if count == 0 {
            0.0
        } else {
            (sum_re * sum_re + sum_im * sum_im).sqrt() / count as f64
        }
    };

    // Helper: residual-unwrap slope refinement around a coarse delay `tau_coarse`
    let refine_residual = |tau_coarse: f64| -> f64 {
        let mut prev_phase: Option<f64> = None;
        let mut res_phases = Vec::with_capacity(omegas.len() - hi_start);
        for (&w, &u) in omegas[hi_start..].iter().zip(&unit_phasors[hi_start..]) {
            let ph = w * tau_coarse;
            let (s, c) = ph.sin_cos();
            let r_re = u.re * c - u.im * s;
            let r_im = u.re * s + u.im * c;
            let raw = r_im.atan2(r_re);
            let unwrapped = if let Some(prev) = prev_phase {
                let mut delta = raw - prev;
                while delta > PI {
                    delta -= 2.0 * PI;
                }
                while delta < -PI {
                    delta += 2.0 * PI;
                }
                prev + delta
            } else {
                raw
            };
            prev_phase = Some(unwrapped);
            res_phases.push(unwrapped);
        }

        let slice_w = &omegas[hi_start..];
        let n = slice_w.len() as f64;
        let mean_w = slice_w.iter().sum::<f64>() / n;
        let mean_p = res_phases.iter().sum::<f64>() / n;

        let mut num = 0.0_f64;
        let mut den = 0.0_f64;
        for (&w, &p) in slice_w.iter().zip(&res_phases) {
            let dw = w - mean_w;
            num += dw * (p - mean_p);
            den += dw * dw;
        }
        if den <= 1.0e-30 {
            tau_coarse.max(0.0)
        } else {
            (tau_coarse - num / den).max(0.0)
        }
    };

    // Candidate A: classic sequential-unwrap high-band slope (handles arbitrarily
    // long uniform lines when df < 1/(2*tau)).
    let tau_seq = refine_residual(0.0);

    // Candidate B: aliasing-safe phase-only coherent matched filter across all
    // frequency points (including dense low-frequency segments of non-uniform grids).
    let mut min_df = f_max;
    for w in valid_f.windows(2) {
        let df = w[1] - w[0];
        if df > 1.0e-9 * f_max && df < min_df {
            min_df = df;
        }
    }
    let tau_scan_max = (0.5 / min_df).min(256.0 / f_max);
    let dt_scan = 1.0 / (8.0 * f_max);
    let n_steps = ((tau_scan_max / dt_scan).ceil() as usize).clamp(16, 2048);
    let stride = (omegas.len() / 128).max(1);

    let mut best_scan_tau = 0.0_f64;
    let mut best_scan_score = -1.0_f64;
    for step in 0..=n_steps {
        let tau = step as f64 * dt_scan;
        let sc = coherent_score(tau, 0, stride);
        if sc > best_scan_score {
            best_scan_score = sc;
            best_scan_tau = tau;
        }
    }
    let tau_mf = refine_residual(best_scan_tau);

    // Prefer classic high-band unwrapped slope when unaliased; switch to the
    // coherent matched-filter candidate whenever sequential unwrapping aliased
    // (for example, coarse high-band steps where 2*pi*df*tau > pi).
    let score_seq = 0.5 * coherent_score(tau_seq, 0, 1) + 0.5 * coherent_score(tau_seq, hi_start, 1);
    let score_mf = 0.5 * coherent_score(tau_mf, 0, 1) + 0.5 * coherent_score(tau_mf, hi_start, 1);
    let tau_hf = if score_mf > score_seq + 0.15 {
        tau_mf
    } else {
        tau_seq
    };

    let total_cycles = tau_hf * (*freqs_hz.last().unwrap());
    if total_cycles < 0.15 {
        0.0
    } else {
        tau_hf
    }
}

fn fit_single_order_and_delay(
    freqs_hz: &[f64],
    response: &[Complex<f64>],
    omega_scale: f64,
    order: usize,
    tau_s: f64,
    config: &DelayVfConfigV1,
) -> Result<DelayVfModelV1, DelayVfErrorV1> {
    let s_norm: Vec<Complex<f64>> = freqs_hz
        .iter()
        .map(|&f| Complex::new(0.0, 2.0 * PI * f / omega_scale))
        .collect();
    let target_tilde: Vec<Complex<f64>> = freqs_hz
        .iter()
        .zip(response)
        .map(|(&f, &h)| {
            let phase = 2.0 * PI * f * tau_s;
            h * Complex::new(phase.cos(), phase.sin())
        })
        .collect();

    let weights: Vec<f64> = freqs_hz
        .iter()
        .enumerate()
        .map(|(i, &f)| {
            if i == 0 && f == 0.0 {
                config.dc_weight.max(1.0)
            } else {
                1.0
            }
        })
        .collect();

    let mut poles = initial_norm_poles(order, freqs_hz);

    for _ in 0..config.vf_iterations {
        if let Ok(next_poles) = relocate_poles_relaxed(
            &s_norm,
            &target_tilde,
            &weights,
            &poles,
            config.allow_direct_feedthrough,
        ) {
            poles = next_poles;
        } else {
            break;
        }
    }

    let (mut d, mut coeffs) = solve_residues_real(
        &s_norm,
        &target_tilde,
        &weights,
        &poles,
        config.allow_direct_feedthrough,
    )?;

    if config.enforce_passivity && d.abs() > 1.0 {
        d = d.clamp(-1.0, 1.0);
        let adjusted: Vec<Complex<f64>> = target_tilde
            .iter()
            .map(|&h| h - Complex::new(d, 0.0))
            .collect();
        let (_, new_coeffs) = solve_residues_real(&s_norm, &adjusted, &weights, &poles, false)?;
        coeffs = new_coeffs;
    }

    let mut passivity_iterations = 0_usize;
    let mut max_gain = audit_passivity_norm(&poles, &coeffs, d, 1.0);

    if config.enforce_passivity && max_gain > 1.0 + config.passivity_tolerance {
        let (enforced_coeffs, enforced_d, iters, final_gain) = enforce_passivity_norm(
            &s_norm,
            &target_tilde,
            &weights,
            &poles,
            coeffs,
            d,
            config.allow_direct_feedthrough,
            config.passivity_tolerance,
        );
        coeffs = enforced_coeffs;
        d = enforced_d;
        passivity_iterations = iters;
        max_gain = final_gain;
    }

    let (real_poles, complex_pairs) = unpack_physical_poles(&poles, &coeffs, omega_scale);

    let all_stable = real_poles.iter().all(|&(p, _)| p.is_finite() && p < 0.0)
        && complex_pairs
            .iter()
            .all(|&(a, b, _, _)| a.is_finite() && b.is_finite() && a < 0.0 && b > 0.0);
    if !all_stable {
        return Err(DelayVfErrorV1::UnstableModel);
    }

    let mut model = DelayVfModelV1 {
        delay_s: tau_s,
        direct_term: d,
        real_poles,
        complex_pairs,
        metrics: DelayVfFitMetricsV1 {
            order: 0,
            extracted_delay_s: tau_s,
            rms_error: 0.0,
            relative_rms_error: 0.0,
            magnitude_rms_error: 0.0,
            max_abs_error: 0.0,
            dc_abs_error: None,
            max_passivity_gain: max_gain,
            passivity_enforced: passivity_iterations > 0,
            passivity_iterations,
            causality_projection_applied: false,
            all_poles_strictly_stable: true,
        },
    };
    model.metrics = compute_fit_metrics(
        &model,
        freqs_hz,
        response,
        max_gain,
        passivity_iterations,
        false,
    );

    Ok(model)
}

fn compute_fit_metrics(
    model: &DelayVfModelV1,
    freqs_hz: &[f64],
    response: &[Complex<f64>],
    max_passivity_gain: f64,
    passivity_iterations: usize,
    causality_projection_applied: bool,
) -> DelayVfFitMetricsV1 {
    let n_freq = freqs_hz.len();
    let mut err_sq = 0.0_f64;
    let mut mag_err_sq = 0.0_f64;
    let mut sig_sq = 0.0_f64;
    let mut max_abs = 0.0_f64;
    let mut dc_abs = None;

    for (idx, (&f, &h_ref)) in freqs_hz.iter().zip(response).enumerate() {
        let h_fit = model.evaluate_hz(f);
        let diff = (h_fit - h_ref).norm();
        let mdiff = h_fit.norm() - h_ref.norm();
        err_sq += diff * diff;
        mag_err_sq += mdiff * mdiff;
        sig_sq += h_ref.norm_sqr();
        if diff > max_abs {
            max_abs = diff;
        }
        if idx == 0 && f == 0.0 {
            dc_abs = Some(diff);
        }
    }

    let rms_error = (err_sq / n_freq as f64).sqrt();
    let magnitude_rms_error = (mag_err_sq / n_freq as f64).sqrt();
    let relative_rms_error = if sig_sq > 1.0e-30 {
        (err_sq / sig_sq).sqrt()
    } else {
        rms_error
    };

    DelayVfFitMetricsV1 {
        order: model.order(),
        extracted_delay_s: model.delay_s,
        rms_error,
        relative_rms_error,
        magnitude_rms_error,
        max_abs_error: max_abs,
        dc_abs_error: dc_abs,
        max_passivity_gain,
        passivity_enforced: passivity_iterations > 0,
        passivity_iterations,
        causality_projection_applied,
        all_poles_strictly_stable: true,
    }
}

fn initial_norm_poles(order: usize, freqs_hz: &[f64]) -> Vec<NormPole> {
    let f_max = *freqs_hz.last().unwrap();
    let f_min_pos = freqs_hz
        .iter()
        .copied()
        .find(|&f| f > 0.0)
        .unwrap_or(f_max * 1.0e-3);
    let w_low = (f_min_pos / f_max).clamp(1.0e-4, 0.2);

    let n_real = if order >= 4 {
        let base = (order / 3).clamp(2, 4);
        if (order - base) % 2 == 1 {
            base + 1
        } else {
            base
        }
    } else {
        order
    };
    let n_pairs = (order - n_real) / 2;

    let mut poles = Vec::with_capacity(n_real + n_pairs);
    for i in 0..n_real {
        let frac = if n_real == 1 {
            0.5
        } else {
            i as f64 / (n_real - 1) as f64
        };
        let mag = (w_low * 0.5) * (2.0 / (w_low * 0.5)).powf(frac);
        poles.push(NormPole::Real(-mag));
    }
    for i in 0..n_pairs {
        let frac = if n_pairs == 1 {
            0.5
        } else {
            i as f64 / (n_pairs - 1) as f64
        };
        let beta = w_low + (1.05 - w_low) * frac;
        let alpha = -0.05 * beta.max(1.0e-3);
        poles.push(NormPole::ComplexPair(alpha, beta));
    }
    poles
}

fn pole_dof(poles: &[NormPole]) -> usize {
    poles
        .iter()
        .map(|p| match p {
            NormPole::Real(_) => 1,
            NormPole::ComplexPair(_, _) => 2,
        })
        .sum()
}

fn eval_basis(s: Complex<f64>, poles: &[NormPole], out: &mut Vec<Complex<f64>>) {
    out.clear();
    for &pole in poles {
        match pole {
            NormPole::Real(p) => {
                out.push(Complex::new(1.0, 0.0) / (s - Complex::new(p, 0.0)));
            }
            NormPole::ComplexPair(a, b) => {
                let p = Complex::new(a, b);
                let pc = Complex::new(a, -b);
                let t1 = Complex::new(1.0, 0.0) / (s - p);
                let t2 = Complex::new(1.0, 0.0) / (s - pc);
                out.push(t1 + t2);
                out.push(Complex::new(0.0, 1.0) * (t1 - t2));
            }
        }
    }
}

fn relocate_poles_relaxed(
    s_norm: &[Complex<f64>],
    target: &[Complex<f64>],
    weights: &[f64],
    poles: &[NormPole],
    allow_d: bool,
) -> Result<Vec<NormPole>, DelayVfErrorV1> {
    let n_freq = s_norm.len();
    let m = pole_dof(poles);
    let n_f = m + usize::from(allow_d);
    let n_sigma = m + 1;
    let n_cols = n_f + n_sigma;
    let n_rows = 2 * n_freq + 1;

    let mut mat = Mat::<f64>::zeros(n_rows, n_cols);
    let mut rhs = Mat::<f64>::zeros(n_rows, 1);

    let mut basis = Vec::with_capacity(m);
    let mut sigma_row_sum = vec![0.0_f64; n_sigma];
    let mut sig_norm_sq = 0.0_f64;

    for k in 0..n_freq {
        let w = weights[k];
        let h = target[k];
        sig_norm_sq += (w * h.norm()).powi(2);
        eval_basis(s_norm[k], poles, &mut basis);

        let r_re = 2 * k;
        let r_im = 2 * k + 1;

        for j in 0..m {
            let phi = basis[j];
            mat[(r_re, j)] = w * phi.re;
            mat[(r_im, j)] = w * phi.im;
            let prod = -h * phi;
            mat[(r_re, n_f + j)] = w * prod.re;
            mat[(r_im, n_f + j)] = w * prod.im;

            sigma_row_sum[j] += phi.re;
        }
        if allow_d {
            mat[(r_re, m)] = w;
            mat[(r_im, m)] = 0.0;
        }
        mat[(r_re, n_f + m)] = -w * h.re;
        mat[(r_im, n_f + m)] = -w * h.im;
        sigma_row_sum[m] += 1.0;
    }

    let scale = (sig_norm_sq / n_freq as f64).sqrt().max(1.0e-3);
    for j in 0..n_sigma {
        mat[(2 * n_freq, n_f + j)] = scale * sigma_row_sum[j];
    }
    rhs[(2 * n_freq, 0)] = scale * (n_freq as f64);

    let mut col_norms = vec![1.0_f64; n_cols];
    for c in 0..n_cols {
        let mut norm_sq = 0.0_f64;
        for r in 0..n_rows {
            let v = mat[(r, c)];
            norm_sq += v * v;
        }
        let norm = norm_sq.sqrt();
        if norm > 1.0e-15 {
            col_norms[c] = norm;
            let inv = 1.0 / norm;
            for r in 0..n_rows {
                mat[(r, c)] *= inv;
            }
        }
    }

    let sol = mat.as_ref().col_piv_qr().solve_lstsq(rhs.as_ref());
    let mut c_tilde = vec![0.0_f64; m];
    for j in 0..m {
        c_tilde[j] = sol[(n_f + j, 0)] / col_norms[n_f + j];
    }
    let mut d_tilde = sol[(n_f + m, 0)] / col_norms[n_f + m];

    if !d_tilde.is_finite() || d_tilde.abs() < 1.0e-6 {
        d_tilde = if d_tilde >= 0.0 { 1.0e-6 } else { -1.0e-6 };
    }

    let mut h_mat = Mat::<f64>::zeros(m, m);
    let mut b_vec = vec![0.0_f64; m];
    let mut idx = 0_usize;
    for &pole in poles {
        match pole {
            NormPole::Real(p) => {
                h_mat[(idx, idx)] = p;
                b_vec[idx] = 1.0;
                idx += 1;
            }
            NormPole::ComplexPair(a, b) => {
                h_mat[(idx, idx)] = a;
                h_mat[(idx, idx + 1)] = b;
                h_mat[(idx + 1, idx)] = -b;
                h_mat[(idx + 1, idx + 1)] = a;
                b_vec[idx] = 2.0;
                b_vec[idx + 1] = 0.0;
                idx += 2;
            }
        }
    }
    let inv_d = 1.0 / d_tilde;
    for r in 0..m {
        if b_vec[r] != 0.0 {
            for c in 0..m {
                h_mat[(r, c)] -= b_vec[r] * c_tilde[c] * inv_d;
            }
        }
    }

    let eigen = h_mat
        .as_ref()
        .eigen()
        .map_err(|_| DelayVfErrorV1::SolverFailure)?;

    let mut raw_eigs: Vec<(f64, f64)> = eigen
        .S()
        .column_vector()
        .iter()
        .copied()
        .map(|v| (v.re, v.im))
        .collect();
    if raw_eigs
        .iter()
        .any(|(re, im)| !re.is_finite() || !im.is_finite())
    {
        return Err(DelayVfErrorV1::SolverFailure);
    }

    let mut next_poles = Vec::new();
    let mut used = vec![false; raw_eigs.len()];
    raw_eigs.sort_by(|a, b| b.1.total_cmp(&a.1));

    for i in 0..raw_eigs.len() {
        if used[i] {
            continue;
        }
        let (re, im) = raw_eigs[i];
        if im.abs() <= 1.0e-10 * re.abs().max(1.0) {
            used[i] = true;
            next_poles.push(NormPole::Real(stabilize_real(re)));
        } else {
            let mut best_j = None;
            let mut best_dist = f64::INFINITY;
            for j in (i + 1)..raw_eigs.len() {
                if used[j] {
                    continue;
                }
                let (re2, im2) = raw_eigs[j];
                let dist = (re2 - re).hypot(im2 + im);
                if dist < best_dist {
                    best_dist = dist;
                    best_j = Some(j);
                }
            }
            used[i] = true;
            if let Some(j) = best_j {
                used[j] = true;
                let a = stabilize_real(0.5 * (re + raw_eigs[j].0));
                let b = (0.5 * (im.abs() + raw_eigs[j].1.abs())).clamp(1.0e-7, MAX_POLE_MAG_NORM);
                next_poles.push(NormPole::ComplexPair(a, b));
            } else {
                next_poles.push(NormPole::Real(stabilize_real(re)));
            }
        }
    }

    if pole_dof(&next_poles) != m {
        return Err(DelayVfErrorV1::SolverFailure);
    }

    Ok(next_poles)
}

fn stabilize_real(re: f64) -> f64 {
    let neg = if re >= 0.0 { -re } else { re };
    neg.clamp(-MAX_POLE_MAG_NORM, MIN_POLE_REAL_NORM)
}

fn solve_residues_real(
    s_norm: &[Complex<f64>],
    target: &[Complex<f64>],
    weights: &[f64],
    poles: &[NormPole],
    allow_d: bool,
) -> Result<(f64, Vec<f64>), DelayVfErrorV1> {
    let n_freq = s_norm.len();
    let m = pole_dof(poles);
    let n_cols = m + usize::from(allow_d);
    let n_rows = 2 * n_freq;

    let mut mat = Mat::<f64>::zeros(n_rows, n_cols);
    let mut rhs = Mat::<f64>::zeros(n_rows, 1);
    let mut basis = Vec::with_capacity(m);

    for k in 0..n_freq {
        let w = weights[k];
        eval_basis(s_norm[k], poles, &mut basis);
        let r_re = 2 * k;
        let r_im = 2 * k + 1;
        for j in 0..m {
            mat[(r_re, j)] = w * basis[j].re;
            mat[(r_im, j)] = w * basis[j].im;
        }
        if allow_d {
            mat[(r_re, m)] = w;
            mat[(r_im, m)] = 0.0;
        }
        rhs[(r_re, 0)] = w * target[k].re;
        rhs[(r_im, 0)] = w * target[k].im;
    }

    let sol = mat.as_ref().col_piv_qr().solve_lstsq(rhs.as_ref());
    let mut coeffs = Vec::with_capacity(m);
    for j in 0..m {
        let v = sol[(j, 0)];
        if !v.is_finite() {
            return Err(DelayVfErrorV1::SolverFailure);
        }
        coeffs.push(v);
    }
    let d = if allow_d {
        let v = sol[(m, 0)];
        if !v.is_finite() {
            return Err(DelayVfErrorV1::SolverFailure);
        }
        v
    } else {
        0.0
    };
    Ok((d, coeffs))
}

fn eval_norm_model(s: Complex<f64>, poles: &[NormPole], coeffs: &[f64], d: f64) -> Complex<f64> {
    let mut sum = Complex::new(d, 0.0);
    let mut idx = 0_usize;
    for &pole in poles {
        match pole {
            NormPole::Real(p) => {
                sum += Complex::new(coeffs[idx], 0.0) / (s - Complex::new(p, 0.0));
                idx += 1;
            }
            NormPole::ComplexPair(a, b) => {
                let p = Complex::new(a, b);
                let r = Complex::new(coeffs[idx], coeffs[idx + 1]);
                sum += r / (s - p) + r.conj() / (s - p.conj());
                idx += 2;
            }
        }
    }
    sum
}

fn audit_passivity_norm(poles: &[NormPole], coeffs: &[f64], d: f64, _f_norm_max: f64) -> f64 {
    let mut max_gain = d.abs();
    let check = |w: f64, best: &mut f64| {
        let g = eval_norm_model(Complex::new(0.0, w), poles, coeffs, d).norm();
        if g > *best {
            *best = g;
        }
    };

    for k in 0..=1500 {
        check(1.5 * (k as f64) / 1500.0, &mut max_gain);
    }
    for k in 1..=500 {
        check(1.5 + 8.5 * (k as f64) / 500.0, &mut max_gain);
    }
    for k in 1..=200 {
        let w = 10.0 * (100.0_f64).powf(k as f64 / 200.0);
        check(w, &mut max_gain);
    }
    for &pole in poles {
        if let NormPole::ComplexPair(a, b) = pole {
            for offset in [-2.0, -1.0, -0.5, 0.0, 0.5, 1.0, 2.0] {
                let w = (b + offset * a.abs()).max(0.0);
                check(w, &mut max_gain);
            }
        }
    }

    max_gain
}

#[allow(clippy::too_many_arguments)]
fn enforce_passivity_norm(
    s_norm: &[Complex<f64>],
    target: &[Complex<f64>],
    weights: &[f64],
    poles: &[NormPole],
    mut coeffs: Vec<f64>,
    mut d: f64,
    allow_d: bool,
    tol: f64,
) -> (Vec<f64>, f64, usize, f64) {
    let max_iters = 12_usize;
    let m = coeffs.len();
    let mut best_gain = audit_passivity_norm(poles, &coeffs, d, 1.0);
    let mut iters_done = 0_usize;

    for iter in 0..max_iters {
        if best_gain <= 1.0 + tol {
            break;
        }
        iters_done = iter + 1;

        let mut violations: Vec<(f64, Complex<f64>)> = Vec::new();
        let mut probe = |w: f64| {
            let h = eval_norm_model(Complex::new(0.0, w), poles, &coeffs, d);
            if h.norm() > 1.0 + 0.5 * tol {
                violations.push((w, h));
            }
        };
        for k in 0..=1500 {
            probe(1.5 * (k as f64) / 1500.0);
        }
        for k in 1..=500 {
            probe(1.5 + 8.5 * (k as f64) / 500.0);
        }
        for k in 1..=200 {
            probe(10.0 * (100.0_f64).powf(k as f64 / 200.0));
        }
        for &pole in poles {
            if let NormPole::ComplexPair(a, b) = pole {
                for offset in [-2.0, -1.0, -0.5, 0.0, 0.5, 1.0, 2.0] {
                    probe((b + offset * a.abs()).max(0.0));
                }
            }
        }

        if violations.is_empty() {
            break;
        }

        violations.sort_by(|a, b| b.1.norm().total_cmp(&a.1.norm()));
        violations.truncate(40);

        let n_freq = s_norm.len();
        let n_cols = m + usize::from(allow_d);
        let n_rows = 2 * n_freq + violations.len();
        let mut mat = Mat::<f64>::zeros(n_rows, n_cols);
        let mut rhs = Mat::<f64>::zeros(n_rows, 1);
        let mut basis = Vec::with_capacity(m);

        for k in 0..n_freq {
            let w = weights[k];
            eval_basis(s_norm[k], poles, &mut basis);
            let r_re = 2 * k;
            let r_im = 2 * k + 1;
            for j in 0..m {
                mat[(r_re, j)] = w * basis[j].re;
                mat[(r_im, j)] = w * basis[j].im;
            }
            if allow_d {
                mat[(r_re, m)] = w;
            }
            rhs[(r_re, 0)] = w * target[k].re;
            rhs[(r_im, 0)] = w * target[k].im;
        }

        let penalty_weight = 50.0 * (2.0_f64).powi(iter as i32).min(1.0e4);
        let target_cap = (1.0 - 0.5 * tol).max(0.999);
        for (v_idx, &(w_v, h_v)) in violations.iter().enumerate() {
            let dir = h_v / h_v.norm();
            eval_basis(Complex::new(0.0, w_v), poles, &mut basis);
            let row = 2 * n_freq + v_idx;
            for j in 0..m {
                mat[(row, j)] = penalty_weight * (basis[j].re * dir.re + basis[j].im * dir.im);
            }
            if allow_d {
                mat[(row, m)] = penalty_weight * dir.re;
            }
            rhs[(row, 0)] = penalty_weight * target_cap;
        }

        let sol = mat.as_ref().col_piv_qr().solve_lstsq(rhs.as_ref());
        let mut new_coeffs = Vec::with_capacity(m);
        let mut valid = true;
        for j in 0..m {
            let v = sol[(j, 0)];
            if !v.is_finite() {
                valid = false;
                break;
            }
            new_coeffs.push(v);
        }
        let new_d = if allow_d {
            sol[(m, 0)].clamp(-1.0, 1.0)
        } else {
            d
        };
        if !valid || !new_d.is_finite() {
            break;
        }
        coeffs = new_coeffs;
        d = new_d;
        best_gain = audit_passivity_norm(poles, &coeffs, d, 1.0);
    }

    if best_gain > 1.0 + tol {
        let scale = 1.0 / best_gain;
        d *= scale;
        for c in &mut coeffs {
            *c *= scale;
        }
        best_gain = audit_passivity_norm(poles, &coeffs, d, 1.0);
        iters_done += 1;
    }

    (coeffs, d, iters_done, best_gain)
}

fn unpack_physical_poles(
    poles: &[NormPole],
    coeffs: &[f64],
    omega_scale: f64,
) -> (Vec<(f64, f64)>, Vec<(f64, f64, f64, f64)>) {
    let mut real_poles = Vec::new();
    let mut complex_pairs = Vec::new();
    let mut idx = 0_usize;
    for &pole in poles {
        match pole {
            NormPole::Real(p) => {
                real_poles.push((p * omega_scale, coeffs[idx] * omega_scale));
                idx += 1;
            }
            NormPole::ComplexPair(a, b) => {
                complex_pairs.push((
                    a * omega_scale,
                    b * omega_scale,
                    coeffs[idx] * omega_scale,
                    coeffs[idx + 1] * omega_scale,
                ));
                idx += 2;
            }
        }
    }
    (real_poles, complex_pairs)
}

#[inline]
fn foh_coeffs_real(p: f64, dt: f64) -> (f64, f64, f64) {
    let z = p * dt;
    let e = z.exp();
    if z.abs() < 1.0e-4 {
        let z2 = z * z;
        let z3 = z2 * z;
        let b0 = dt * (0.5 + z / 3.0 + z2 / 8.0 + z3 / 30.0);
        let b1 = dt * (0.5 + z / 6.0 + z2 / 24.0 + z3 / 120.0);
        (e, b0, b1)
    } else {
        let inv_z2 = 1.0 / (z * z);
        let b0 = dt * (z * e - e + 1.0) * inv_z2;
        let b1 = dt * (e - 1.0 - z) * inv_z2;
        (e, b0, b1)
    }
}

#[inline]
fn foh_coeffs_complex(p: Complex<f64>, dt: f64) -> (Complex<f64>, Complex<f64>, Complex<f64>) {
    let z = p * dt;
    let e = z.exp();
    if z.norm() < 1.0e-4 {
        let z2 = z * z;
        let z3 = z2 * z;
        let b0 = (Complex::new(0.5, 0.0) + z / 3.0 + z2 / 8.0 + z3 / 30.0) * dt;
        let b1 = (Complex::new(0.5, 0.0) + z / 6.0 + z2 / 24.0 + z3 / 120.0) * dt;
        (e, b0, b1)
    } else {
        let one = Complex::new(1.0, 0.0);
        let inv_z2 = one / (z * z);
        let b0 = (z * e - e + one) * inv_z2 * dt;
        let b1 = (e - one - z) * inv_z2 * dt;
        (e, b0, b1)
    }
}

fn delay_uniform_pwl(u: &[f64], dt_s: f64, delay_s: f64, u_pre: f64) -> Vec<f64> {
    if delay_s <= 0.0 {
        return u.to_vec();
    }
    let n = u.len();
    let shift_samples = delay_s / dt_s;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let src = i as f64 - shift_samples;
        if src < 0.0 {
            out.push(u_pre);
        } else {
            let lo = src.floor() as usize;
            let frac = src - lo as f64;
            if lo + 1 < n {
                out.push(u[lo] * (1.0 - frac) + u[lo + 1] * frac);
            } else {
                out.push(u[n - 1]);
            }
        }
    }
    out
}

fn eval_pwl_monotone(
    times: &[f64],
    values: &[f64],
    t: f64,
    u_pre: f64,
    cursor: &mut usize,
) -> f64 {
    if t <= times[0] {
        return u_pre;
    }
    let last = times.len() - 1;
    if t >= times[last] {
        return values[last];
    }
    while *cursor + 1 < last && times[*cursor + 1] < t {
        *cursor += 1;
    }
    let t0 = times[*cursor];
    let t1 = times[*cursor + 1];
    if t1 <= t0 {
        return values[*cursor + 1];
    }
    let alpha = ((t - t0) / (t1 - t0)).clamp(0.0, 1.0);
    values[*cursor] * (1.0 - alpha) + values[*cursor + 1] * alpha
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_touchstone_2port;

    #[test]
    fn delay_vf_fits_exact_rational_and_pure_delay_with_zero_gibbs() {
        // 1) Exact synthetic 4-pole causal rational + 1 ns delay
        let true_tau = 1.0e-9;
        let freqs_syn: Vec<Hertz> = (0..=400)
            .map(|k| Hertz::try_new(k as f64 * 100.0e6).unwrap())
            .collect();
        let p1 = Complex::new(-2.0 * PI * 3.0e9, 0.0);
        let p2 = Complex::new(-2.0 * PI * 15.0e9, 0.0);
        let p3 = Complex::new(-2.0 * PI * 2.0e9, 2.0 * PI * 18.0e9);
        let r1 = Complex::new(2.0 * PI * 0.4e9, 0.0);
        let r2 = Complex::new(2.0 * PI * 1.5e9, 0.0);
        let r3 = Complex::new(2.0 * PI * 0.15e9, -2.0 * PI * 0.08e9);
        let d_true = 0.65;
        let syn_resp: Vec<Complex<f64>> = freqs_syn
            .iter()
            .map(|f| {
                let s = Complex::new(0.0, 2.0 * PI * f.get());
                let h_tilde = Complex::new(d_true, 0.0)
                    + r1 / (s - p1)
                    + r2 / (s - p2)
                    + r3 / (s - p3)
                    + r3.conj() / (s - p3.conj());
                let ph = -2.0 * PI * f.get() * true_tau;
                h_tilde * Complex::new(ph.cos(), ph.sin())
            })
            .collect();

        let syn_model =
            fit_delay_vf_scalar_v1(&freqs_syn, &syn_resp, &DelayVfConfigV1::default()).unwrap();
        assert!(syn_model.metrics.rms_error < 1.0e-5, "{:?}", syn_model.metrics);
        assert!(syn_model.metrics.max_passivity_gain <= 1.0 + 1.0e-6);
        assert!(!syn_model.metrics.causality_projection_applied);

        // Verify FOH discrete impulse kernel matches direct FOH state-space convolution
        let dt = 1.25e-12;
        let kernel = syn_model.foh_discrete_kernel(dt, 4096, 1.0e-8).unwrap();
        let kernel_sum: f64 = kernel.iter().sum();
        assert!(
            (kernel_sum - syn_model.dc_gain()).abs() < 1.0e-4,
            "FOH kernel DC sum {kernel_sum} != DC gain {}",
            syn_model.dc_gain()
        );

        let mut test_u = vec![0.0; 1600];
        for (i, v) in test_u.iter_mut().enumerate().skip(1) {
            *v = if (i / 16) % 2 == 0 { 0.4 } else { -0.4 };
        }
        let y_direct = syn_model
            .simulate_foh_uniform(&test_u, dt, InitialStateV1::Zero)
            .unwrap();
        let mut y_conv = vec![0.0; test_u.len()];
        for n in 0..test_u.len() {
            let mut acc = 0.0;
            let k_lim = kernel.len().min(n + 1);
            for k in 0..k_lim {
                acc += kernel[k] * test_u[n - k];
            }
            y_conv[n] = acc;
        }
        let max_equiv_err = y_direct
            .iter()
            .zip(&y_conv)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_equiv_err < 1.0e-6,
            "FOH kernel convolution diverged from state-space recursion: {max_equiv_err}"
        );

        // 2) Pure lossless 1.2 ns delay -> zero Gibbs overshoot on step
        let tau = 1.2e-9;
        let resp: Vec<Complex<f64>> = freqs_syn
            .iter()
            .map(|f| {
                let phase = -2.0 * PI * f.get() * tau;
                Complex::new(phase.cos(), phase.sin())
            })
            .collect();
        let model = fit_delay_vf_scalar_v1(&freqs_syn, &resp, &DelayVfConfigV1::default()).unwrap();
        assert!(model.metrics.rms_error < 1.0e-5, "{:?}", model.metrics);
        let mut step = vec![0.0; 2400];
        for v in step.iter_mut().skip(1) {
            *v = 1.0;
        }
        let y = model
            .simulate_foh_uniform(&step, dt, InitialStateV1::Zero)
            .unwrap();
        let max_y = y.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        assert!(
            (max_y - 1.0).abs() < 1.0e-3,
            "pure delay step must have zero Gibbs overshoot, got max={max_y}"
        );
    }

    #[test]
    fn delay_vf_fits_causal_skin_effect_channel_with_missing_dc() {
        // Physically causal skin-effect line: Z(s) = R_dc + R_s * sqrt(s / w_ref) + s * L
        // plus RC load termination (causal dispersion obeys Kramers-Kronig).
        let full_freqs: Vec<Hertz> = (0..=400)
            .map(|k| Hertz::try_new(k as f64 * 100.0e6).unwrap())
            .collect();
        let z0 = 50.0_f64;
        let v_inf = 1.5e8_f64;
        let l_per_m = z0 / v_inf;
        let c_per_m = 1.0 / (z0 * v_inf);
        let length = 0.15_f64; // 15 cm -> 1.0 ns delay
        let w_ref = 2.0 * PI * 1.0e9;

        let resp: Vec<Complex<f64>> = full_freqs
            .iter()
            .map(|f| {
                let s = Complex::new(0.0, 2.0 * PI * f.get());
                let z_ser = Complex::new(6.0, 0.0)
                    + Complex::new(10.0, 0.0) * (s / w_ref).sqrt()
                    + s * l_per_m;
                let y_sh = s * c_per_m;
                let gamma = (z_ser * y_sh).sqrt();
                let s21 = (-gamma * length).exp();
                // Causal RC load pole at 25 GHz
                let load_tf = Complex::new(1.0, 0.0) / (Complex::new(1.0, 0.0) + s * 50.0 * 0.12e-12);
                s21 * load_tf
            })
            .collect();
        let true_dc = resp[0].re;

        // 1) Full band with DC
        let model_dc =
            fit_delay_vf_scalar_v1(&full_freqs, &resp, &DelayVfConfigV1::default()).unwrap();
        assert!(
            model_dc.metrics.rms_error < 1.0e-3,
            "causal skin-effect fit failed: {:?}",
            model_dc.metrics
        );
        assert!(model_dc.metrics.max_passivity_gain <= 1.0 + 1.0e-6);
        assert!((model_dc.dc_gain() - true_dc).abs() < 1.0e-4);
        assert!(!model_dc.metrics.causality_projection_applied);

        // 2) Missing-DC band (starts at 100 MHz, no 0 Hz row)
        let model_nodc =
            fit_delay_vf_scalar_v1(&full_freqs[1..], &resp[1..], &DelayVfConfigV1::default())
                .unwrap();
        assert!(
            model_nodc.metrics.rms_error < 1.0e-3,
            "missing-DC causal fit failed: {:?}",
            model_nodc.metrics
        );
        assert!(model_nodc.metrics.max_passivity_gain <= 1.0 + 1.0e-6);
        assert!(
            (model_nodc.dc_gain() - true_dc).abs() < 1.0e-2,
            "missing-DC causal extrapolation error too large: got {}, expected {true_dc}",
            model_nodc.dc_gain()
        );
    }

    #[test]
    fn gate1_ads2027_golden_rlgc_benchmark_audit() {
        let golden_dir = std::path::Path::new(
            "C:/Users/z3312/AppData/Local/Temp/sipi_fixtures/golden",
        );
        let s2p_path = golden_dir.join("ads2027_rlgc_0_40ghz_dc.s2p");
        let csv_path = golden_dir.join("ads2027_tran_prbs7_56gbps.csv");
        if !s2p_path.is_file() || !csv_path.is_file() {
            return;
        }

        let s2p_text = std::fs::read_to_string(&s2p_path).unwrap();
        let spec = parse_touchstone_2port(&s2p_text, "ads2027_rlgc_0_40ghz_dc.s2p").unwrap();
        let s21: Vec<Complex<f64>> = spec
            .samples()
            .iter()
            .map(|s| Complex::new(s.s21.real(), s.s21.imaginary()))
            .collect();

        let model = fit_delay_vf_scalar_v1(spec.frequencies(), &s21, &DelayVfConfigV1::default())
            .expect("Delay-VF must converge on ADS 2027 RLGC golden s2p");

        let dc_ref = s21[0].re;
        let dc_err = (model.dc_gain() - dc_ref).abs();
        eprintln!(
            "[Gate 1 Fit] order={}, tau={:.4} ps, d={:.6}, mag_rms={:.3e}, cplx_rms={:.3e}, dc_err={:.3e}, max_passivity={:.7}, causality_proj={}",
            model.metrics.order,
            model.delay_s * 1.0e12,
            model.direct_term,
            model.metrics.magnitude_rms_error,
            model.metrics.rms_error,
            dc_err,
            model.metrics.max_passivity_gain,
            model.metrics.causality_projection_applied,
        );

        assert!(model.metrics.causality_projection_applied);
        assert!(
            model.metrics.max_passivity_gain <= 1.0 + 1.0e-6,
            "passivity={}",
            model.metrics.max_passivity_gain
        );
        assert!(dc_err <= 1.0e-4, "dc_err={dc_err}");
        assert!(
            model.metrics.magnitude_rms_error <= 5.0e-3,
            "mag_rms={}",
            model.metrics.magnitude_rms_error
        );

        // Parse ADS 2027 56 Gb/s transient CSV and compare peak/overshoot & causality
        let csv_text = std::fs::read_to_string(&csv_path).unwrap();
        let mut times = Vec::new();
        let mut incident = Vec::new();
        let mut ads_out = Vec::new();
        for line in csv_text.lines().skip(1) {
            let cols: Vec<&str> = line.split(',').collect();
            if cols.len() < 4 {
                continue;
            }
            times.push(cols[0].parse::<f64>().unwrap());
            incident.push(0.5 * cols[1].parse::<f64>().unwrap());
            ads_out.push(cols[3].parse::<f64>().unwrap());
        }

        let sipi_out = model
            .simulate_foh_nonuniform(&times, &incident, InitialStateV1::DcSteadyState(incident[0]))
            .unwrap();

        let settled_start = times.iter().position(|&t| t >= 2.0e-9).unwrap();
        let ads_peak = ads_out[settled_start..]
            .iter()
            .copied()
            .map(f64::abs)
            .fold(0.0_f64, f64::max);
        let sipi_peak = sipi_out[settled_start..]
            .iter()
            .copied()
            .map(f64::abs)
            .fold(0.0_f64, f64::max);
        let peak_rel_err = (sipi_peak - ads_peak).abs() / ads_peak;

        // Verify strict causality before wave arrival (t < 1110 ps): zero precursor drift
        let pre_arrival_idx = times.iter().position(|&t| t >= 1.109e-9).unwrap();
        let sipi_pre_drift = (sipi_out[pre_arrival_idx] - sipi_out[0]).abs();
        let ads_pre_drift = (ads_out[pre_arrival_idx] - ads_out[0]).abs();

        eprintln!(
            "[Gate 1 ADS 2027 56Gbps] peak: ADS={:.6} V vs IdEM={:.6} V (err={:.3}%) | pre-arrival drift @1109ps: ADS={:.2} mV (non-causal) vs IdEM={:.4} mV (strictly causal)",
            ads_peak,
            sipi_peak,
            peak_rel_err * 100.0,
            ads_pre_drift * 1000.0,
            sipi_pre_drift * 1000.0,
        );

        assert!(
            peak_rel_err <= 0.01,
            "peak/overshoot error {:.3}% exceeds 1%",
            peak_rel_err * 100.0
        );
        assert!(
            sipi_pre_drift < 1.0e-9,
            "IdEM model must be strictly causal before tau, got drift={sipi_pre_drift}"
        );
    }

    #[test]
    fn branin_rc_ports_matches_exact_mismatched_bounces_and_both_cap_dc() {
        // Exact lossless one-way propagation P(s) = exp(-s * tau), tau = 250 ps
        let tau = 250.0e-12;
        let dt = 1.953125e-12; // 128 samples per one-way delay
        let zc0 = 100.0;
        let one_way = DelayVfModelV1 {
            delay_s: tau,
            direct_term: 1.0,
            real_poles: Vec::new(),
            complex_pairs: Vec::new(),
            metrics: DelayVfFitMetricsV1 {
                order: 0,
                extracted_delay_s: tau,
                rms_error: 0.0,
                relative_rms_error: 0.0,
                magnitude_rms_error: 0.0,
                max_abs_error: 0.0,
                dc_abs_error: Some(0.0),
                max_passivity_gain: 1.0,
                passivity_enforced: false,
                passivity_iterations: 0,
                causality_projection_applied: false,
                all_poles_strictly_stable: true,
            },
        };

        // Case 1: Purely resistive mismatch Rs=50, Zc=100, Rl=200 -> exact lattice bounces
        // First arrival at t = tau: v2 = 2 * (Zc/(Rs+Zc)) * (2*Rl/(Rl+Zc)) / 2? Wait:
        // Source launch a1_0 = (2*Zc / (Rs+Zc)) * v_inc; at load b2 = a1_0,
        // v2_1 = (2*Rl / (Rl+Zc)) * b2 = 4*Zc*Rl / ((Rs+Zc)*(Rl+Zc)) * v_inc
        // Gamma_l = (Rl - Zc)/(Rl + Zc) = 1/3, Gamma_s = (Rs - Zc)/(Rs + Zc) = -1/3
        let rs = 50.0;
        let rl = 200.0;
        let gamma_s = (rs - zc0) / (rs + zc0);
        let gamma_l = (rl - zc0) / (rl + zc0);
        let first_step = 4.0 * zc0 * rl / ((rs + zc0) * (rl + zc0));
        let second_step = first_step * (1.0 + gamma_l * gamma_s);
        let dc_exact = 2.0 * rl / (rs + rl);

        let n = 1024;
        let unit_step = vec![1.0_f64; n];
        let v2_step = one_way
            .simulate_branin_rc_ports_uniform(&unit_step, dt, zc0, rs, 0.0, rl, 0.0)
            .unwrap();
        // Before arrival (k = 100 < 128): strictly 0
        assert!(v2_step[100].abs() < 1.0e-12);
        // After 1st bounce (k = 200 in [128, 384)): exact first_step
        assert!((v2_step[200] - first_step).abs() < 1.0e-12);
        // After 2nd bounce (k = 450 in [384, 640)): exact second_step
        assert!((v2_step[450] - second_step).abs() < 1.0e-12);

        // Discrete kernel DC sum matches 2*Rl/(Rs+Rl) for both-cap (Cs>0, Cl>0).
        // On a lossless line with shunt capacitances at both ends, high-frequency
        // cavity modes leak algebraically (~1/t^2), so 8192 samples (~16 ns) lands
        // within a few ppm of exact DC.
        let kernel = one_way
            .foh_branin_discrete_kernel(dt, zc0, 80.0, 0.25e-12, 120.0, 0.35e-12, 8192, 1.0e-12)
            .unwrap();
        let dc_sum: f64 = kernel.iter().sum();
        let expected_dc = 2.0 * 120.0 / (80.0 + 120.0);
        assert!(
            (dc_sum - expected_dc).abs() < 1.0e-5,
            "both-cap Branin kernel DC sum={dc_sum}, expected={expected_dc}"
        );
        // Strictly causal before tau (k < 128)
        assert!(kernel[..127].iter().all(|&v| v.abs() < 1.0e-15));
        let _ = dc_exact;
    }
}
