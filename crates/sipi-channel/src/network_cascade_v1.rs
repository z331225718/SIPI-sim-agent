#![forbid(unsafe_code)]

//! Typed Touchstone network workflow, port mapping, multi-stage cascade,
//! frequency-domain loading, and single final FD-to-TD transformation.
//!
//! This module implements the clean-room frequency-domain network assembly
//! without piece-wise impulse truncation, intermediate S-parameter fitting,
//! or implicit grid interpolation.

use std::{error::Error, fmt};

use rustfft::{FftPlanner, num_complex::Complex};
use sipi_types::{Complex64, Hertz, Ohms, Seconds};

use crate::{FourPortS, TwoPortS};

const NUMERICAL_EPSILON: f64 = 1.0e-15;
const PASSIVITY_TOLERANCE: f64 = 1.0e-10;
const RECIPROCITY_TOLERANCE: f64 = 1.0e-10;

/// Upper bound for the discrete-kernel IFFT length. The frequency grid and the
/// target sample interval jointly determine `N_fft = 1 / (df * dt)`, so a
/// caller that pairs a tiny step with a tiny interval can otherwise request an
/// allocation far beyond physical memory. The certified one-sided sample
/// budgets stay far below this bound, so the request fails closed instead.
const MAX_DISCRETE_KERNEL_FFT_LENGTH: usize = 1 << 24;

/// Errors arising during Touchstone network admission, port mapping,
/// cascade, termination loading, or FD-to-TD transformation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CascadeError {
    EmptyFrequencyGrid,
    TooFewSamples,
    NonIncreasingFrequency,
    NonPositiveImpedance,
    InvalidPortIndex,
    DuplicatePortIndex,
    FrequencyGridMismatch { expected_len: usize, actual_len: usize },
    FrequencyValuesMismatch { index: usize },
    SingularCascadeDenominator { frequency_hz_bits: u64 },
    SingularTerminationDenominator { frequency_hz_bits: u64 },
    NonFiniteCalculation,
    NonUniformFrequencyGrid,
    /// The grid starts above DC but its first sample does not sit on an FFT bin
    /// of the requested step, so a DC bin cannot be synthesized without
    /// silently shifting the frequency axis. A real HFSS 3D Layout export that
    /// starts at, for example, 1 GHz with a 0.125 GHz step is DC aligned and is
    /// accepted; an arbitrary first point is not.
    FrequencyGridNotDcAligned,
    InvalidNyquistGrid,
    FftLengthOverflow,
    InverseImaginaryResidue,
    /// The fitted phase ramp is not the ramp of a passive network, so the DC
    /// limit it implies cannot be trusted. Folding a measured phase step into
    /// the principal interval is ambiguous once the step exceeds 180 deg; the
    /// causal branch resolves the ambiguity only while the fit stays inside the
    /// physical envelope. Beyond it, the sign of `cos(phi_0)` is a coin flip and
    /// writing either answer into the DC bin silently scales the whole channel
    /// by -1. Callers must refuse the run instead of synthesizing.
    NonCausalDcPhaseFit {
        /// Fitted group delay, in seconds. Negative for a non-causal ramp.
        group_delay_s_bits: u64,
        /// Fitted phase intercept `phi_0`, in degrees.
        phase_fit_deg_bits: u64,
        /// Upper bound the fitted delay was compared against, in seconds.
        bound_s_bits: u64,
        /// Measured frequency step of the fit, in hertz. Zero when unknown.
        step_hz_bits: u64,
        /// Lowest measured frequency of the fit window, in hertz.
        first_hz_bits: u64,
        /// Which of the checks failed.
        reason: DcPhaseFitRejectionV1,
    },
}

/// Why a fitted DC phase ramp was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DcPhaseFitRejectionV1 {
    /// `tau < 0`: the phase rises with frequency, which a passive network
    /// cannot do. Either the measurement is active or the sweep is aliased.
    NegativeGroupDelay,
    /// `tau` exceeds one whole turn per measured step (`tau > 1/df`). The
    /// sweep cannot express a delay that long, so the unwrap has no way to
    /// recover it: any answer would be a guess. This is a property of the
    /// measurement grid, not of the channel — a long cable measured with a
    /// coarse step lands here — so the message says which step would suffice.
    GroupDelayBeyondBound,
    /// The fitted DC gain of a **transmission** parameter came out negative
    /// with a magnitude that matters **on a sweep whose phase had to be
    /// unfolded** (`aliased_steps > 0`). There a negative `cos(phi_0)` is the
    /// signature of whole turns lost between adjacent measured points: `phi_0`
    /// picked up `360 * m * f_min / df`.
    ///
    /// A negative DC transmission is not wrong by itself — a differential pair
    /// crossed in a connector, a reversed transformer or a swapped pin pair
    /// all give `S21(0) = -1`. On a sweep that never exceeded 180 deg per
    /// measured step the unwrap is unambiguous, so the sign is measured rather
    /// than decoded and a polarity inversion is accepted and written as -1.
    /// Reflection parameters are exempt everywhere: a reflection coefficient
    /// may be negative at DC and its sign is set by the impedance mismatch.
    NegativeTransmissionDcGain,
}

impl DcPhaseFitRejectionV1 {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NegativeGroupDelay => "negative_group_delay",
            Self::GroupDelayBeyondBound => "group_delay_beyond_bound",
            Self::NegativeTransmissionDcGain => "negative_transmission_dc_gain",
        }
    }
}

/// What the fitted parameter means physically, which decides how much of the
/// phase fit can be checked against a prior.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DcParameterRoleV1 {
    /// S11 / S22: the sign of a reflection coefficient at DC is set by the
    /// impedance mismatch and carries no information, so only the delay itself
    /// is checked.
    Reflection,
    /// S21 / S12 and any loaded voltage transfer: a passive through path has a
    /// positive real DC transmission coefficient, so a negative one is a sign
    /// that the unwrap lost a whole turn.
    Transmission,
}

impl DcParameterRoleV1 {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reflection => "reflection",
            Self::Transmission => "transmission",
        }
    }
}

impl fmt::Display for CascadeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyFrequencyGrid => write!(f, "network cascade error: empty frequency grid"),
            Self::TooFewSamples => write!(
                f,
                "network cascade error: at least two distinct frequency points are required"
            ),
            Self::NonIncreasingFrequency => write!(
                f,
                "network cascade error: frequency points are not strictly increasing"
            ),
            Self::NonPositiveImpedance => {
                write!(f, "network cascade error: reference impedance is not positive")
            }
            Self::InvalidPortIndex => {
                write!(f, "network cascade error: port index outside the 4-port range")
            }
            Self::DuplicatePortIndex => {
                write!(f, "network cascade error: port map repeats a port index")
            }
            Self::FrequencyGridMismatch {
                expected_len,
                actual_len,
            } => write!(
                f,
                "network cascade error: frequency grid length mismatch ({expected_len} vs {actual_len})"
            ),
            Self::FrequencyValuesMismatch { index } => write!(
                f,
                "network cascade error: cascaded stages disagree on the frequency at index {index}"
            ),
            Self::SingularCascadeDenominator { frequency_hz_bits } => write!(
                f,
                "network cascade error: singular cascade denominator at frequency bits {frequency_hz_bits}"
            ),
            Self::SingularTerminationDenominator { frequency_hz_bits } => write!(
                f,
                "network cascade error: singular termination denominator at frequency bits {frequency_hz_bits}"
            ),
            Self::NonFiniteCalculation => {
                write!(f, "network cascade error: non-finite intermediate value")
            }
            Self::NonUniformFrequencyGrid => write!(
                f,
                "network cascade error: the frequency grid is not uniform; resample it onto a uniform grid before the FD-to-TD step"
            ),
            Self::FrequencyGridNotDcAligned => write!(
                f,
                "network cascade error: the grid has no f=0 sample and its first point is not an integer multiple of the frequency step, so a DC bin cannot be synthesized on the same FFT lattice"
            ),
            Self::InvalidNyquistGrid => write!(
                f,
                "network cascade error: frequency step and sample interval do not yield an even FFT length"
            ),
            Self::FftLengthOverflow => write!(
                f,
                "network cascade error: requested discrete-kernel FFT length exceeds the bounded limit"
            ),
            Self::InverseImaginaryResidue => write!(
                f,
                "network cascade error: inverse transform left a non-negligible imaginary residue"
            ),
            Self::NonCausalDcPhaseFit {
                group_delay_s_bits,
                phase_fit_deg_bits,
                bound_s_bits,
                step_hz_bits,
                first_hz_bits,
                reason,
            } => {
                let group_delay = f64::from_bits(*group_delay_s_bits);
                let phase_fit = f64::from_bits(*phase_fit_deg_bits);
                let bound = f64::from_bits(*bound_s_bits);
                let step_hz = f64::from_bits(*step_hz_bits);
                let first_hz = f64::from_bits(*first_hz_bits);
                write!(
                    f,
                    "network cascade error: the fitted DC phase ramp is not a passive ramp ({}); \
                     group_delay = {} s, phi_0 = {} deg, bound = {} s",
                    reason.as_str(),
                    group_delay,
                    phase_fit,
                    bound,
                )?;
                match reason {
                    DcPhaseFitRejectionV1::GroupDelayBeyondBound => write!(
                        f,
                        " — the measured step of {step_hz} Hz allows at most one turn ({} ns) of \
                         delay per point, and this sweep cannot resolve a {} ns channel: the grid \
                         is too coarse for the delay, not the channel at fault. Supply a frequency \
                         step below {} Hz (or a measured f = 0 row)",
                        bound * 1e9,
                        group_delay * 1e9,
                        if group_delay > 0.0 { 1.0 / group_delay } else { 0.0 },
                    ),
                    DcPhaseFitRejectionV1::NegativeGroupDelay => write!(
                        f,
                        " — the phase advances with frequency, which no passive network does; \
                         supply a denser sweep or a measured f = 0 row"
                    ),
                    DcPhaseFitRejectionV1::NegativeTransmissionDcGain => write!(
                        f,
                        " — this through path fitted a negative DC gain, and with its lowest \
                         measured point at {first_hz} Hz ({} times the {step_hz} Hz step) the sweep \
                         cannot tell that apart from a longer delay with a positive DC gain: each \
                         whole turn moves phi_0 by 360 deg times that ratio, which flips the sign. \
                         A polarity inversion is physical and is accepted whenever the sign is \
                         invariant over those turns — i.e. when the lowest point is a whole \
                         multiple of the step — so the remedy is a measured f = 0 row, or a grid \
                         whose lowest point is a whole multiple of its own step",
                        if step_hz > 0.0 { first_hz / step_hz } else { 0.0 },
                    ),
                }
            }
        }
    }
}

impl Error for CascadeError {}

/// Port mapping policy for 4-port single-ended Touchstone data
/// to 2-port differential mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortMapV1 {
    /// Standard Touchstone column-major mapping (default in S4P files):
    /// Port 1 = TX+, Port 2 = RX+, Port 3 = TX-, Port 4 = RX-.
    TxPlusRxPlusTxMinusRxMinus,
    /// Adjacent differential pair mapping:
    /// Port 1 = TX+, Port 2 = TX-, Port 3 = RX+, Port 4 = RX-.
    TxPlusTxMinusRxPlusRxMinus,
    /// Explicit 0-indexed port mapping: [TX+, TX-, RX+, RX-].
    Custom([usize; 4]),
}

impl PortMapV1 {
    /// Return the 0-indexed port indices `[tx_plus, tx_minus, rx_plus, rx_minus]`.
    pub const fn port_indices(self) -> [usize; 4] {
        match self {
            Self::TxPlusRxPlusTxMinusRxMinus => [0, 2, 1, 3],
            Self::TxPlusTxMinusRxPlusRxMinus => [0, 1, 2, 3],
            Self::Custom(indices) => indices,
        }
    }
}

/// Convert a single-ended 4-port S-parameter matrix to a 2-port differential
/// S-parameter matrix (Sdd) using the specified port mapping.
///
/// All four elements of the differential matrix (Sdd11, Sdd12, Sdd21, Sdd22)
/// are computed and retained; Sdd21 is never taken in isolation.
pub fn four_port_to_differential_two_port(
    matrix: FourPortS,
    port_map: PortMapV1,
) -> Result<TwoPortS, CascadeError> {
    let [p1, p2, p3, p4] = port_map.port_indices();
    if p1 >= 4 || p2 >= 4 || p3 >= 4 || p4 >= 4 {
        return Err(CascadeError::InvalidPortIndex);
    }
    if p1 == p2 || p1 == p3 || p1 == p4 || p2 == p3 || p2 == p4 || p3 == p4 {
        return Err(CascadeError::DuplicatePortIndex);
    }

    let s = |out: usize, inc: usize| -> Result<Complex<f64>, CascadeError> {
        let val = matrix.at(out, inc).ok_or(CascadeError::InvalidPortIndex)?;
        Ok(Complex::new(val.real(), val.imaginary()))
    };

    // Mixed-mode modal decomposition:
    // Input differential pair: port p1 (+), port p2 (-)
    // Output differential pair: port p3 (+), port p4 (-)
    // Sdd11 = 0.5 * (S[p1,p1] - S[p1,p2] - S[p2,p1] + S[p2,p2])
    // Sdd12 = 0.5 * (S[p1,p3] - S[p1,p4] - S[p2,p3] + S[p2,p4])
    // Sdd21 = 0.5 * (S[p3,p1] - S[p3,p2] - S[p4,p1] + S[p4,p2])
    // Sdd22 = 0.5 * (S[p3,p3] - S[p3,p4] - S[p4,p3] + S[p4,p4])
    let sdd11 = (s(p1, p1)? - s(p1, p2)? - s(p2, p1)? + s(p2, p2)?) * 0.5;
    let sdd12 = (s(p1, p3)? - s(p1, p4)? - s(p2, p3)? + s(p2, p4)?) * 0.5;
    let sdd21 = (s(p3, p1)? - s(p3, p2)? - s(p4, p1)? + s(p4, p2)?) * 0.5;
    let sdd22 = (s(p3, p3)? - s(p3, p4)? - s(p4, p3)? + s(p4, p4)?) * 0.5;

    let to_c64 = |c: Complex<f64>| -> Result<Complex64, CascadeError> {
        Complex64::try_new(c.re, c.im).map_err(|_| CascadeError::NonFiniteCalculation)
    };

    Ok(TwoPortS {
        s11: to_c64(sdd11)?,
        s12: to_c64(sdd12)?,
        s21: to_c64(sdd21)?,
        s22: to_c64(sdd22)?,
    })
}

/// Mixed-mode modal diagnostics for a 4-port network.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MixedModeDiagnosticsV1 {
    pub sdd21_mag: f64,
    pub scc21_mag: f64,
    pub scd21_mag: f64,
    pub sdc21_mag: f64,
    pub mode_conversion_ratio: f64,
}

/// Compute mixed-mode components and conversion ratio for diagnostic inspection.
pub fn analyze_mixed_mode_components(
    matrix: FourPortS,
    port_map: PortMapV1,
) -> Result<MixedModeDiagnosticsV1, CascadeError> {
    let [p1, p2, p3, p4] = port_map.port_indices();
    let s = |out: usize, inc: usize| -> Result<Complex<f64>, CascadeError> {
        let val = matrix.at(out, inc).ok_or(CascadeError::InvalidPortIndex)?;
        Ok(Complex::new(val.real(), val.imaginary()))
    };

    let sdd21 = (s(p3, p1)? - s(p3, p2)? - s(p4, p1)? + s(p4, p2)?) * 0.5;
    let scc21 = (s(p3, p1)? + s(p3, p2)? + s(p4, p1)? + s(p4, p2)?) * 0.5;
    let scd21 = (s(p3, p1)? - s(p3, p2)? + s(p4, p1)? - s(p4, p2)?) * 0.5;
    let sdc21 = (s(p3, p1)? + s(p3, p2)? - s(p4, p1)? - s(p4, p2)?) * 0.5;

    let sdd = sdd21.norm();
    let scc = scc21.norm();
    let scd = scd21.norm();
    let sdc = sdc21.norm();
    let mode_conv = if sdd > NUMERICAL_EPSILON {
        scd / sdd
    } else {
        0.0
    };

    Ok(MixedModeDiagnosticsV1 {
        sdd21_mag: sdd,
        scc21_mag: scc,
        scd21_mag: scd,
        sdc21_mag: sdc,
        mode_conversion_ratio: mode_conv,
    })
}

/// Cascade two 2-port S-parameter networks connected in series:
/// Output (port 2) of network A connected to input (port 1) of network B.
///
/// Uses the exact, closed-form Redheffer star product without matrix inversion:
///
///   D = 1 - S22_A * S11_B
///   S11 = S11_A + (S12_A * S11_B * S21_A) / D
///   S21 = (S21_A * S21_B) / D
///   S12 = (S12_A * S12_B) / D
///   S22 = S22_B + (S21_B * S22_A * S12_B) / D
pub fn cascade_two_ports(a: TwoPortS, b: TwoPortS) -> Result<TwoPortS, CascadeError> {
    let a11 = Complex::new(a.s11.real(), a.s11.imaginary());
    let a12 = Complex::new(a.s12.real(), a.s12.imaginary());
    let a21 = Complex::new(a.s21.real(), a.s21.imaginary());
    let a22 = Complex::new(a.s22.real(), a.s22.imaginary());

    let b11 = Complex::new(b.s11.real(), b.s11.imaginary());
    let b12 = Complex::new(b.s12.real(), b.s12.imaginary());
    let b21 = Complex::new(b.s21.real(), b.s21.imaginary());
    let b22 = Complex::new(b.s22.real(), b.s22.imaginary());

    let one = Complex::new(1.0, 0.0);
    let denominator = one - a22 * b11;
    if denominator.norm() < NUMERICAL_EPSILON {
        return Err(CascadeError::SingularCascadeDenominator {
            frequency_hz_bits: 0,
        });
    }

    let s11 = a11 + (a12 * b11 * a21) / denominator;
    let s21 = (a21 * b21) / denominator;
    let s12 = (a12 * b12) / denominator;
    let s22 = b22 + (b21 * a22 * b12) / denominator;

    let to_c64 = |c: Complex<f64>| -> Result<Complex64, CascadeError> {
        if !c.re.is_finite() || !c.im.is_finite() {
            return Err(CascadeError::NonFiniteCalculation);
        }
        Complex64::try_new(c.re, c.im).map_err(|_| CascadeError::NonFiniteCalculation)
    };

    Ok(TwoPortS {
        s11: to_c64(s11)?,
        s12: to_c64(s12)?,
        s21: to_c64(s21)?,
        s22: to_c64(s22)?,
    })
}

/// A 2-port network sampled over a discrete frequency grid.
#[derive(Clone, Debug, PartialEq)]
pub struct TwoPortSpectrumV1 {
    name: String,
    reference_impedance: Ohms,
    frequencies: Vec<Hertz>,
    samples: Vec<TwoPortS>,
}

impl TwoPortSpectrumV1 {
    pub fn try_new(
        name: impl Into<String>,
        reference_impedance: Ohms,
        frequencies: Vec<Hertz>,
        samples: Vec<TwoPortS>,
    ) -> Result<Self, CascadeError> {
        if reference_impedance.get() <= 0.0 {
            return Err(CascadeError::NonPositiveImpedance);
        }
        if frequencies.is_empty() {
            return Err(CascadeError::EmptyFrequencyGrid);
        }
        if frequencies.len() < 2 {
            return Err(CascadeError::TooFewSamples);
        }
        if frequencies.len() != samples.len() {
            return Err(CascadeError::FrequencyGridMismatch {
                expected_len: frequencies.len(),
                actual_len: samples.len(),
            });
        }
        for window in frequencies.windows(2) {
            if window[1].get() <= window[0].get() {
                return Err(CascadeError::NonIncreasingFrequency);
            }
        }
        Ok(Self {
            name: name.into(),
            reference_impedance,
            frequencies,
            samples,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn reference_impedance(&self) -> Ohms {
        self.reference_impedance
    }

    pub fn frequencies(&self) -> &[Hertz] {
        &self.frequencies
    }

    pub fn samples(&self) -> &[TwoPortS] {
        &self.samples
    }

    pub fn sample_count(&self) -> usize {
        self.samples.len()
    }
}

/// Cascade a sequence of two-port network stages on a common frequency grid.
///
/// If fewer than 1 stage is provided, returns an error.
/// If 1 stage is provided, returns a clone of that stage.
/// If 2 or more stages are provided, cascades them sequentially.
pub fn cascade_network_stages(
    name: impl Into<String>,
    stages: &[TwoPortSpectrumV1],
) -> Result<TwoPortSpectrumV1, CascadeError> {
    if stages.is_empty() {
        return Err(CascadeError::TooFewSamples);
    }
    let first = &stages[0];
    let freq_len = first.frequencies().len();
    let ref_z = first.reference_impedance();

    // Verify all stages share the exact same frequency grid and reference impedance
    for (stage_idx, stage) in stages.iter().enumerate().skip(1) {
        if stage.frequencies().len() != freq_len {
            return Err(CascadeError::FrequencyGridMismatch {
                expected_len: freq_len,
                actual_len: stage.frequencies().len(),
            });
        }
        for (i, (&f_expected, &f_actual)) in first
            .frequencies()
            .iter()
            .zip(stage.frequencies())
            .enumerate()
        {
            if f_expected.get().to_bits() != f_actual.get().to_bits() {
                return Err(CascadeError::FrequencyValuesMismatch { index: i });
            }
        }
        if (stage.reference_impedance().get() - ref_z.get()).abs() > NUMERICAL_EPSILON {
            return Err(CascadeError::NonPositiveImpedance);
        }
        let _ = stage_idx;
    }

    let mut cumulative_samples = first.samples().to_vec();

    for next_stage in &stages[1..] {
        for (i, next_sample) in next_stage.samples().iter().enumerate() {
            cumulative_samples[i] = match cascade_two_ports(cumulative_samples[i], *next_sample) {
                Ok(cascaded) => cascaded,
                Err(CascadeError::SingularCascadeDenominator { .. }) => {
                    return Err(CascadeError::SingularCascadeDenominator {
                        frequency_hz_bits: first.frequencies()[i].get().to_bits(),
                    });
                }
                Err(err) => return Err(err),
            };
        }
    }

    TwoPortSpectrumV1::try_new(
        name,
        ref_z,
        first.frequencies().to_vec(),
        cumulative_samples,
    )
}

/// Frequency grid and Nyquist coverage diagnostics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrequencyGridCoverageV1 {
    pub is_uniform: bool,
    pub frequency_step_hz: Option<f64>,
    pub has_dc: bool,
    pub min_frequency_hz: f64,
    pub max_frequency_hz: f64,
    pub nyquist_frequency_hz: Option<f64>,
    pub nyquist_coverage_ratio: Option<f64>,
    pub nyquist_adequate: Option<bool>,
}

/// Assess frequency grid coverage, uniformity, and Nyquist adequacy without modifying points.
pub fn assess_frequency_grid_coverage(
    frequencies: &[Hertz],
    target_dt: Option<Seconds>,
) -> Result<FrequencyGridCoverageV1, CascadeError> {
    if frequencies.len() < 2 {
        return Err(CascadeError::TooFewSamples);
    }
    let min_f = frequencies[0].get();
    let max_f = frequencies[frequencies.len() - 1].get();
    let has_dc = min_f == 0.0;

    let mut is_uniform = true;
    let initial_step = frequencies[1].get() - frequencies[0].get();
    for window in frequencies.windows(2) {
        let step = window[1].get() - window[0].get();
        if (step - initial_step).abs() > 1e-9 * initial_step.max(1.0) {
            is_uniform = false;
            break;
        }
    }
    let frequency_step_hz = if is_uniform { Some(initial_step) } else { None };

    let (nyquist_f, ratio, adequate) = if let Some(dt) = target_dt {
        if dt.get() > 0.0 {
            let nyq = 0.5 / dt.get();
            let r = max_f / nyq;
            (Some(nyq), Some(r), Some(max_f >= nyq * (1.0 - 1e-9)))
        } else {
            (None, None, None)
        }
    } else {
        (None, None, None)
    };

    Ok(FrequencyGridCoverageV1 {
        is_uniform,
        frequency_step_hz,
        has_dc,
        min_frequency_hz: min_f,
        max_frequency_hz: max_f,
        nyquist_frequency_hz: nyquist_f,
        nyquist_coverage_ratio: ratio,
        nyquist_adequate: adequate,
    })
}

/// Sampled passivity evaluation across a 2-port spectrum.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DetailedPassivityDiagnosticsV1 {
    pub passes_bound: bool,
    pub worst_frequency_hz: f64,
    pub worst_index: usize,
    pub maximum_singular_value: f64,
}

/// Evaluate maximum singular value at every frequency point to assess passivity.
pub fn evaluate_sampled_passivity(
    network: &TwoPortSpectrumV1,
) -> Result<DetailedPassivityDiagnosticsV1, CascadeError> {
    let mut worst_sigma = 0.0_f64;
    let mut worst_index = 0;
    let mut worst_freq = 0.0_f64;

    for (index, (&freq, &sample)) in network.frequencies().iter().zip(network.samples()).enumerate() {
        let a = Complex::new(sample.s11.real(), sample.s11.imaginary());
        let b = Complex::new(sample.s12.real(), sample.s12.imaginary());
        let c = Complex::new(sample.s21.real(), sample.s21.imaginary());
        let d = Complex::new(sample.s22.real(), sample.s22.imaginary());
        // Form Hermitian matrix M = S^H * S
        // M11 = |a|^2 + |c|^2
        // M22 = |b|^2 + |d|^2
        // M12 = a* b + c* d
        // Eigenvalues: lambda = (M11 + M22 +/- sqrt((M11 - M22)^2 + 4 |M12|^2)) / 2
        // Using the sum of squares avoids catastrophic cancellation.
        let m11 = a.norm_sqr() + c.norm_sqr();
        let m22 = b.norm_sqr() + d.norm_sqr();
        let m12 = a.conj() * b + c.conj() * d;
        let diff = m11 - m22;
        let disc = (diff * diff + 4.0 * m12.norm_sqr()).sqrt();
        let lambda_max = (m11 + m22 + disc) * 0.5;
        let sigma_max = lambda_max.max(0.0).sqrt();

        if sigma_max > worst_sigma {
            worst_sigma = sigma_max;
            worst_index = index;
            worst_freq = freq.get();
        }
    }

    Ok(DetailedPassivityDiagnosticsV1 {
        passes_bound: worst_sigma <= 1.0 + PASSIVITY_TOLERANCE,
        worst_frequency_hz: worst_freq,
        worst_index,
        maximum_singular_value: worst_sigma,
    })
}

/// Sampled reciprocity evaluation across a 2-port spectrum.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DetailedReciprocityDiagnosticsV1 {
    pub passes_bound: bool,
    pub worst_frequency_hz: f64,
    pub worst_index: usize,
    pub maximum_difference: f64,
}

/// Evaluate |S12 - S21| at every frequency point to assess reciprocity.
pub fn evaluate_sampled_reciprocity(
    network: &TwoPortSpectrumV1,
) -> Result<DetailedReciprocityDiagnosticsV1, CascadeError> {
    let mut worst_diff = 0.0_f64;
    let mut worst_index = 0;
    let mut worst_freq = 0.0_f64;

    for (index, (&freq, &sample)) in network.frequencies().iter().zip(network.samples()).enumerate() {
        let s12 = Complex::new(sample.s12.real(), sample.s12.imaginary());
        let s21 = Complex::new(sample.s21.real(), sample.s21.imaginary());
        let diff = (s12 - s21).norm();

        if diff > worst_diff {
            worst_diff = diff;
            worst_index = index;
            worst_freq = freq.get();
        }
    }

    Ok(DetailedReciprocityDiagnosticsV1 {
        passes_bound: worst_diff <= RECIPROCITY_TOLERANCE,
        worst_frequency_hz: worst_freq,
        worst_index,
        maximum_difference: worst_diff,
    })
}

/// Termination parameters for source or load.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerminationParamsV1 {
    pub resistance_ohms: Ohms,
    pub capacitance_farads: f64,
}

impl TerminationParamsV1 {
    pub fn new(resistance_ohms: Ohms, capacitance_farads: f64) -> Result<Self, CascadeError> {
        if resistance_ohms.get() <= 0.0 || !capacitance_farads.is_finite() || capacitance_farads < 0.0 {
            return Err(CascadeError::NonPositiveImpedance);
        }
        Ok(Self {
            resistance_ohms,
            capacitance_farads,
        })
    }
}

/// Calculate the loaded voltage transfer function H(f) = Vload(f) / Vhalf_open(f)
/// for a 2-port network with explicit source and load terminations.
///
/// Vhalf_open is half of the open-circuit source voltage: V_source = 2 * Vhalf_open.
/// Source capacitance Cs sits in shunt on the line side of Rs, dividing the
/// Thevenin open-circuit source by `source_divisor = 1 + j*w*Rs*Cs`:
///
///   source_divisor = 1 + j*w*Rs*Cs
///   Zs(w) = Rs / source_divisor
///   Zl(w) = Rl / (1 + j*w*Rl*Cl)
///   Gamma_s = (Zs - Z0) / (Zs + Z0)
///   Gamma_l = (Zl - Z0) / (Zl + Z0)
///
///   source_launch = (1 - Gamma_s) / source_divisor = 2*Z0 / (Rs + Z0 * source_divisor)
///   H(f) = source_launch * (1 + Gamma_l) * S21 /
///          [ (1 - S11*Gamma_s)*(1 - S22*Gamma_l) - S12*S21*Gamma_s*Gamma_l ]
pub fn calculate_loaded_voltage_transfer(
    network: &TwoPortSpectrumV1,
    source: TerminationParamsV1,
    load: TerminationParamsV1,
) -> Result<Vec<Complex<f64>>, CascadeError> {
    let z0 = network.reference_impedance().get();
    let rs = source.resistance_ohms.get();
    let cs = source.capacitance_farads;
    let rl = load.resistance_ohms.get();
    let cl = load.capacitance_farads;

    let one = Complex::new(1.0, 0.0);
    let mut transfer = Vec::with_capacity(network.sample_count());

    for (&freq, &sample) in network.frequencies().iter().zip(network.samples()) {
        let f = freq.get();
        let omega = 2.0 * std::f64::consts::PI * f;

        let source_divisor = if cs > 0.0 && omega > 0.0 {
            Complex::new(1.0, omega * rs * cs)
        } else {
            one
        };
        let zs = Complex::new(rs, 0.0) / source_divisor;

        let zl = if cl > 0.0 && omega > 0.0 {
            Complex::new(rl, 0.0) / Complex::new(1.0, omega * rl * cl)
        } else {
            Complex::new(rl, 0.0)
        };

        let gamma_s = (zs - z0) / (zs + z0);
        let gamma_l = (zl - z0) / (zl + z0);

        let s11 = Complex::new(sample.s11.real(), sample.s11.imaginary());
        let s12 = Complex::new(sample.s12.real(), sample.s12.imaginary());
        let s21 = Complex::new(sample.s21.real(), sample.s21.imaginary());
        let s22 = Complex::new(sample.s22.real(), sample.s22.imaginary());

        let denom = (one - s11 * gamma_s) * (one - s22 * gamma_l) - s12 * s21 * gamma_s * gamma_l;
        if denom.norm() < NUMERICAL_EPSILON {
            return Err(CascadeError::SingularTerminationDenominator {
                frequency_hz_bits: f.to_bits(),
            });
        }

        // Exact Thevenin launch factor without spurious (1 + j*w*Rs*Cs) numerator zero.
        let source_launch = Complex::new(2.0 * z0, 0.0) / (Complex::new(rs, 0.0) + z0 * source_divisor);
        let num = source_launch * (one + gamma_l) * s21;
        let h = num / denom;
        if !h.re.is_finite() || !h.im.is_finite() {
            return Err(CascadeError::NonFiniteCalculation);
        }
        transfer.push(h);
    }

    Ok(transfer)
}

/// Number of lowest measured points the DC magnitude extrapolation may use.
///
/// Two points are enough to define a line; the third makes the fit a
/// least-squares line instead of an exact interpolation of one noisy pair, but
/// the window stays short so the local curvature above the sweep start does not
/// dominate the extrapolated intercept.
pub const DC_EXTRAPOLATION_POINT_LIMIT: usize = 3;

/// Number of lowest measured points the DC phase (group-delay) fit may use.
///
/// Three points pin a line through the unwrapped phase without reaching far
/// enough up the sweep for a dispersive line to bend it.
pub const DC_PHASE_POINT_LIMIT: usize = 3;

/// How the f = 0 value of a sampled spectrum was obtained.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DcSynthesisMethodV1 {
    /// The grid carried a measured f = 0 sample; nothing was synthesized.
    Measured,
    /// No measured f = 0 sample: `|X(0)|` was extrapolated linearly from the
    /// lowest measured magnitudes and the phase was set to zero. This is the
    /// magnitude half of the problem only; prefer
    /// [`DcSynthesisMethodV1::LinearPhaseDeembedded`] when phases are available.
    MagnitudeLinearExtrapolation,
    /// No measured f = 0 sample: the linear phase `-2*pi*f*tau + phi_0` was
    /// fitted on the lowest measured points and removed, `|X(0)|` was
    /// extrapolated linearly, and the DC value is `|X(0)| * exp(j*phi_0)`.
    /// A lossless line has `phi_0 = 0`, so the sign comes out of the physics
    /// instead of out of a rotation that has nothing to do with DC.
    LinearPhaseDeembedded,
    /// The local slope extrapolates to a non-positive DC magnitude (a notch
    /// sits just above the sweep start), so the lowest measured magnitude was
    /// held at DC instead of inventing a value the data cannot support.
    LowestMeasuredMagnitudeHeld,
}

impl DcSynthesisMethodV1 {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Measured => "measured_f=0",
            Self::MagnitudeLinearExtrapolation => "linear_magnitude_extrapolation",
            Self::LinearPhaseDeembedded => "linear_phase_deembedded_extrapolation",
            Self::LowestMeasuredMagnitudeHeld => "lowest_measured_magnitude_held_at_dc",
        }
    }
}

/// Record of how a DC bin was obtained, detailed enough to be recomputed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DcMagnitudeExtrapolationV1 {
    pub method: DcSynthesisMethodV1,
    /// Measured magnitude points the magnitude fit used (0 when measured).
    pub points_used: usize,
    /// `|X(0)|` — the extrapolated magnitude, before any phase is applied.
    pub value: f64,
    /// `phi_0` of the fitted linear phase `phi(f) = phi_0 - 360*tau*f`, in
    /// degrees. Zero when no phase fit was made.
    pub phase_fit_deg: f64,
    /// `tau` of that fit, in seconds. Zero when no phase fit was made.
    pub group_delay_s: f64,
    /// Measured points the phase fit used (0 when no phase fit was made).
    pub points_used_phase: usize,
    /// Measured phase steps that had to be folded down a full turn to stay
    /// causal. Non-zero means the sweep is aliased: the true step exceeds
    /// 180 deg, so only the causality assumption says which way it went.
    pub aliased_steps: usize,
    /// Largest |phase step| between adjacent fit points, in degrees, measured
    /// after unwrapping. Above 180 deg the measurement itself is ambiguous.
    pub largest_phase_step_deg: f64,
}

/// Linear de-delayed model of one S parameter near DC.
///
/// `X(f) = (a + b*f) * exp(j * (phi_0 - 360*tau*f))`. The magnitude is linear
/// in frequency and the phase is the linear delay ramp that dominates any
/// electrically long interconnect. Evaluating it at `f = 0` gives the DC
/// limit; evaluating it below the measured band replaces a zero-order hold
/// that would otherwise drop an entirely different phasor into the grid.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DcLinearModelV1 {
    pub magnitude_intercept: f64,
    pub magnitude_slope_per_hz: f64,
    pub phase_intercept_deg: f64,
    pub group_delay_s: f64,
    pub magnitude_points: usize,
    pub phase_points: usize,
    /// See [`DcMagnitudeExtrapolationV1::aliased_steps`].
    pub aliased_steps: usize,
    /// See [`DcMagnitudeExtrapolationV1::largest_phase_step_deg`].
    pub largest_phase_step_deg: f64,
}

impl DcLinearModelV1 {
    pub fn magnitude_at(&self, frequency_hz: f64) -> f64 {
        self.magnitude_intercept + self.magnitude_slope_per_hz * frequency_hz
    }

    pub fn phase_deg_at(&self, frequency_hz: f64) -> f64 {
        self.phase_intercept_deg - 360.0 * self.group_delay_s * frequency_hz
    }

    /// Complex value of the model at `frequency_hz`.
    pub fn evaluate(&self, frequency_hz: f64) -> Complex<f64> {
        let magnitude = self.magnitude_at(frequency_hz);
        let phase = self.phase_deg_at(frequency_hz).to_radians();
        Complex::new(magnitude * phase.cos(), magnitude * phase.sin())
    }
}

/// Least-squares line through `|X|` against `f / f0`.
///
/// Returns `(intercept, slope_per_hz, points)`. Normalising by the lowest
/// measured frequency keeps the 2x2 normal equations well conditioned when the
/// first step is a small fraction of `f0`.
fn fit_magnitude_line(
    frequencies: &[Hertz],
    magnitudes: &[f64],
) -> Option<(f64, f64, usize)> {
    let count = frequencies.len().min(DC_EXTRAPOLATION_POINT_LIMIT);
    if count < 2 {
        return None;
    }
    let f0 = frequencies[0].get();
    let n = count as f64;
    let (mut sx, mut sy, mut sxx, mut sxy) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    for index in 0..count {
        let x = frequencies[index].get() / f0;
        let y = magnitudes[index];
        sx += x;
        sy += y;
        sxx += x * x;
        sxy += x * y;
    }
    let denominator = n * sxx - sx * sx;
    // Scale the degeneracy test by the magnitude of the normal-equation terms:
    // `n*sxx` is O(n) and an absolute epsilon would never fire.
    if denominator.abs() <= 1e-12 * (n * sxx).max(1.0) {
        return None;
    }
    let intercept = (sy * sxx - sx * sxy) / denominator;
    // Slope in per-hertz units, recovered from the f/f0 normalisation.
    let slope = ((n * sxy - sx * sy) / denominator) / f0;
    if !intercept.is_finite() || !slope.is_finite() {
        return None;
    }
    Some((intercept, slope, count))
}

/// Unwrap a phase sequence along the **causal** branch.
///
/// A passive network has a non-negative group delay, so `phi(f) = phi_0 -
/// 360*tau*f` must not increase with frequency: every measured step belongs to
/// `(-360 deg, 0]`. Folding to the principal interval `(-180, 180]` alone picks
/// the wrong member of that interval whenever a measured step exceeds 180 deg,
/// which is ordinary on a coarse sweep of an electrically long channel: a true
/// -200 deg step folds to +160 deg, the fit then carries a `+360/df` slope bias
/// and a `-360*f_min/df` intercept bias, and once the intercept wraps to
/// +/-180 deg the synthesized DC gain comes out with the wrong sign.
///
/// The two steps are therefore applied in order: fold into `(-180, 180]`, then
/// move a positive residual down by a full turn. A step that is genuinely
/// positive (an active or non-causal measurement) is indistinguishable from
/// this aliased branch here; `fit_linear_phase` rejects a fit whose implied
/// delay exceeds what the measured step can resolve, instead of guessing.
fn unwrap_phase_deg(phases: &[f64]) -> Vec<f64> {
    let mut unwrapped = Vec::with_capacity(phases.len());
    for &phase in phases {
        match unwrapped.last() {
            None => unwrapped.push(phase),
            Some(&previous) => {
                let mut delta = phase - previous;
                while delta > 180.0 {
                    delta -= 360.0;
                }
                while delta <= -180.0 {
                    delta += 360.0;
                }
                // Causal branch: a delay ramp can only fall with frequency.
                // `delta` is now in (-180, 180]; a positive value is the
                // aliased image of a step in (-360, -180).
                if delta > 0.0 {
                    delta -= 360.0;
                }
                unwrapped.push(previous + delta);
            }
        }
    }
    unwrapped
}

/// Result of the linear phase fit, including how many measured steps had to
/// be moved to the causal branch.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PhaseFitV1 {
    phase_intercept_deg: f64,
    group_delay_s: f64,
    points_used: usize,
    /// Lowest frequency of the fit window, in hertz. Together with the measured
    /// step it defines the whole-turn lattice the intercept is ambiguous over.
    first_frequency_hz: f64,
    /// Measured steps whose principal value was positive and therefore had to
    /// be folded down a full turn to stay causal. Non-zero means the sweep is
    /// aliased: the step exceeds 180 deg and only the causality assumption says
    /// which way it went.
    aliased_steps: usize,
    /// Largest |step| after unwrapping, in degrees. A value above 180 deg is
    /// the direct signature of an aliased measurement.
    largest_step_deg: f64,
}

/// How far the fitted DC transmission coefficient may lean negative before the
/// fit is refused, expressed as `|cos(phi_0)|`.
///
/// A through path that is positive at DC has `cos(phi_0) > 0`. Between `0` and
/// `-0.05` the extrapolated DC value is within 5 % of zero, so its sign moves
/// the result by less than the extrapolation error itself and the fit is
/// accepted either way; beyond that the sign is a real statement.
const DC_TRANSMISSION_SIGN_TOLERANCE: f64 = 0.05;

/// Whether the sign of `cos(phi_0)` survives every whole-turn ambiguity the
/// sweep admits.
///
/// A phase fit through `n` measured points leaves whole turns undetermined:
/// adding `m` turns to every measured step shifts the intercept by
/// `-360 * m * f_min / step`, which fits the same measured phases exactly. When
/// `f_min / step` is an integer that shift is a whole number of turns, so
/// `phi_0` is unchanged modulo 360 and the sign is measured rather than
/// decoded — a negative one is then a real polarity inversion (a crossed
/// differential pair, a reversed transformer, swapped pins) and must be
/// accepted.
///
/// When `f_min / step` is not an integer the shift lands on a different
/// residue, and because the residues it reaches are spaced by `360/q` for a
/// rational ratio `p/q`, some member of the lattice crosses the real axis:
/// the sign is a coin flip and the run must be refused.
fn dc_sign_survives_the_turn_lattice(first_hz: f64, step_hz: f64) -> bool {
    // Written as an explicit finiteness test so a NaN step or a NaN first
    // frequency answers "no" instead of slipping through a comparison.
    if !step_hz.is_finite() || step_hz <= 0.0 || !first_hz.is_finite() {
        return false;
    }
    let ratio = first_hz / step_hz;
    (ratio - ratio.round()).abs() <= 1e-9 * ratio.abs().max(1.0)
}

impl PhaseFitV1 {
    /// Refuse a fit that no passive network could have produced.
    ///
    /// The residual cannot decide this: three points leave two degrees of
    /// freedom, so a whole-turn-shifted slope fits the measured phases just as
    /// exactly as the right one (verified on the real ADS decimations, where
    /// both branches leave a 0.00 deg residual). Only a physical prior can.
    fn validate(
        &self,
        step_hz: f64,
        role: DcParameterRoleV1,
    ) -> Result<(), CascadeError> {
        if self.points_used < 2 {
            return Ok(());
        }
        let reject = |reason| CascadeError::NonCausalDcPhaseFit {
            group_delay_s_bits: self.group_delay_s.to_bits(),
            phase_fit_deg_bits: self.phase_intercept_deg.to_bits(),
            bound_s_bits: if step_hz > 0.0 {
                (1.0 / step_hz).to_bits()
            } else {
                f64::INFINITY.to_bits()
            },
            step_hz_bits: step_hz.to_bits(),
            first_hz_bits: self.first_frequency_hz.to_bits(),
            reason,
        };
        // A passive network cannot advance in phase with frequency.
        if self.group_delay_s < 0.0 {
            return Err(reject(DcPhaseFitRejectionV1::NegativeGroupDelay));
        }
        // The causal branch of `unwrap_phase_deg` folds each measured step into
        // (-360, 0] deg, so the delay it can represent is bounded by one whole
        // turn per measured step. A larger fit means the fit window and the
        // measured step disagree and the slope is meaningless. This is a
        // property of the measurement grid: a 50 ns cable swept at 0.5 GHz
        // steps lands here, and the remedy is a finer step, not a new channel.
        if step_hz > 0.0 && self.group_delay_s > 1.0 / step_hz {
            return Err(reject(DcPhaseFitRejectionV1::GroupDelayBeyondBound));
        }
        // A negative DC transmission is evidence of a lost whole turn only when
        // the sweep admits one. `aliased_steps` is not the discriminator: the
        // real ADS channel decimated to a 1 GHz step from 2.5 GHz folds to a
        // -40 deg step and reports `aliased_steps = 0` while its true rotation
        // is -400 deg per point, so keying off that counter would let the D1e
        // defect straight back in. The lattice of whole turns is the
        // discriminator — see `dc_sign_survives_the_turn_lattice`. When the
        // sign survives it, the sweep measured a polarity inversion and the fit
        // is written with the negative sign it found; otherwise the sign is a
        // coin flip and the run is refused.
        if role == DcParameterRoleV1::Transmission
            && self.phase_intercept_deg.to_radians().cos() < -DC_TRANSMISSION_SIGN_TOLERANCE
            && !dc_sign_survives_the_turn_lattice(self.first_frequency_hz, step_hz)
        {
            return Err(reject(DcPhaseFitRejectionV1::NegativeTransmissionDcGain));
        }
        Ok(())
    }
}

/// Fit `phi(f) = phi_0 - 360*tau*f` on the lowest measured points.
///
/// A single measured point cannot define a slope, so it yields `tau = 0` and
/// the phase of that point.
fn fit_linear_phase(frequencies: &[Hertz], values: &[Complex<f64>]) -> PhaseFitV1 {
    let count = frequencies.len().min(DC_PHASE_POINT_LIMIT);
    if count == 0 {
        return PhaseFitV1 {
            phase_intercept_deg: 0.0,
            group_delay_s: 0.0,
            points_used: 0,
            first_frequency_hz: frequencies.first().map(|f| f.get()).unwrap_or(0.0),
            aliased_steps: 0,
            largest_step_deg: 0.0,
        };
    }
    let phases = (0..count)
        .map(|index| {
            let value = values[index];
            value.im.atan2(value.re).to_degrees()
        })
        .collect::<Vec<_>>();
    if count == 1 {
        return PhaseFitV1 {
            phase_intercept_deg: phases[0],
            group_delay_s: 0.0,
            points_used: 1,
            first_frequency_hz: frequencies.first().map(|f| f.get()).unwrap_or(0.0),
            aliased_steps: 0,
            largest_step_deg: 0.0,
        };
    }
    let unwrapped = unwrap_phase_deg(&phases);
    let mut aliased_steps = 0_usize;
    let mut largest_step_deg = 0.0_f64;
    for pair in unwrapped.windows(2) {
        let step = pair[1] - pair[0];
        largest_step_deg = largest_step_deg.max(step.abs());
        if step < -180.0 {
            aliased_steps += 1;
        }
    }
    let n = count as f64;
    let (mut sx, mut sy, mut sxx, mut sxy) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    for index in 0..count {
        let x = frequencies[index].get();
        let y = unwrapped[index];
        sx += x;
        sy += y;
        sxx += x * x;
        sxy += x * y;
    }
    let denominator = n * sxx - sx * sx;
    if denominator.abs() <= 1e-12 * (n * sxx).max(1.0) {
        return PhaseFitV1 {
            phase_intercept_deg: unwrapped[0],
            group_delay_s: 0.0,
            points_used: count,
            first_frequency_hz: frequencies.first().map(|f| f.get()).unwrap_or(0.0),
            aliased_steps,
            largest_step_deg,
        };
    }
    let slope_deg_per_hz = (n * sxy - sx * sy) / denominator;
    let intercept = (sy * sxx - sx * sxy) / denominator;
    if !slope_deg_per_hz.is_finite() || !intercept.is_finite() {
        return PhaseFitV1 {
            phase_intercept_deg: unwrapped[0],
            group_delay_s: 0.0,
            points_used: count,
            first_frequency_hz: frequencies.first().map(|f| f.get()).unwrap_or(0.0),
            aliased_steps,
            largest_step_deg,
        };
    }
    // phi(f) = phi_0 - 360 * tau * f, so tau = -slope / 360.
    let group_delay_s = -slope_deg_per_hz / 360.0;
    // A delay ramp can push the intercept several turns away from zero; the
    // value only matters modulo 360, and reporting 360 deg instead of 0 would
    // make the record look like a sign problem when it is not.
    let mut phase_intercept_deg = intercept % 360.0;
    if phase_intercept_deg > 180.0 {
        phase_intercept_deg -= 360.0;
    } else if phase_intercept_deg <= -180.0 {
        phase_intercept_deg += 360.0;
    }
    PhaseFitV1 {
        phase_intercept_deg,
        group_delay_s,
        points_used: count,
        first_frequency_hz: frequencies[0].get(),
        aliased_steps,
        largest_step_deg,
    }
}

/// Fit the de-delayed DC model of one complex sampled response.
///
/// The parameter is treated as a reflection coefficient, so only the delay
/// itself is checked against a prior. Callers that know the parameter is a
/// through path must use [`fit_dc_linear_model_for_role`] so a sign flip caused
/// by lost whole turns is refused instead of synthesized.
pub fn fit_dc_linear_model(
    frequencies: &[Hertz],
    values: &[Complex<f64>],
) -> Result<DcLinearModelV1, CascadeError> {
    fit_dc_linear_model_for_role(frequencies, values, DcParameterRoleV1::Reflection)
}

/// Fit the de-delayed DC model of one complex sampled response, refusing a fit
/// that no passive network could have produced.
///
/// `role` decides whether the sign of the extrapolated DC value is itself a
/// physical statement (see [`DcParameterRoleV1`]).
pub fn fit_dc_linear_model_for_role(
    frequencies: &[Hertz],
    values: &[Complex<f64>],
    role: DcParameterRoleV1,
) -> Result<DcLinearModelV1, CascadeError> {
    if frequencies.len() < 2 || frequencies.len() != values.len() {
        return Err(CascadeError::TooFewSamples);
    }
    let magnitudes = values.iter().map(|value| value.norm()).collect::<Vec<_>>();
    let (magnitude_intercept, magnitude_slope_per_hz, magnitude_points) =
        fit_magnitude_line(frequencies, &magnitudes).ok_or(CascadeError::TooFewSamples)?;
    let phase = fit_linear_phase(frequencies, values);
    let step_hz = frequencies[1].get() - frequencies[0].get();
    phase.validate(step_hz, role)?;
    Ok(DcLinearModelV1 {
        magnitude_intercept,
        magnitude_slope_per_hz,
        phase_intercept_deg: phase.phase_intercept_deg,
        group_delay_s: phase.group_delay_s,
        magnitude_points,
        phase_points: phase.points_used,
        aliased_steps: phase.aliased_steps,
        largest_phase_step_deg: phase.largest_step_deg,
    })
}

/// Extrapolate the DC magnitude of a sampled spectrum from its lowest points.
///
/// A phase-rotated sample is not a DC value. On a 0.25 m line the measured
/// `S21` already sits at -20 deg at 0.05 GHz, so copying `Re(S21)` into the DC
/// bin scales the gain by `cos(20 deg) = 0.94`. The DC limit of a passive
/// network is real, so this keeps the magnitude and zeroes the phase,
/// extrapolating `|X|` linearly through the lowest
/// [`DC_EXTRAPOLATION_POINT_LIMIT`] measured points (2 when only 2 exist).
///
/// This is the magnitude-only entry point: it reports `phi_0 = 0` and cannot
/// recover a polarity inversion. Callers that have the complex samples must
/// use [`extrapolate_spectrum_at_dc`].
pub fn extrapolate_magnitude_at_dc(
    frequencies: &[Hertz],
    magnitudes: &[f64],
) -> Result<DcMagnitudeExtrapolationV1, CascadeError> {
    if frequencies.is_empty() || frequencies.len() != magnitudes.len() {
        return Err(CascadeError::TooFewSamples);
    }
    if frequencies[0].get() == 0.0 {
        return Ok(DcMagnitudeExtrapolationV1 {
            method: DcSynthesisMethodV1::Measured,
            points_used: 0,
            value: magnitudes[0].abs(),
            phase_fit_deg: 0.0,
            group_delay_s: 0.0,
            points_used_phase: 0,
            aliased_steps: 0,
            largest_phase_step_deg: 0.0,
        });
    }
    let Some((intercept, _, count)) = fit_magnitude_line(frequencies, magnitudes) else {
        return Err(CascadeError::TooFewSamples);
    };
    if intercept <= 0.0 {
        // The local slope does not extrapolate to a positive DC magnitude
        // (for example a notch just above the sweep start). Holding the lowest
        // measured magnitude is the only statement the data supports.
        return Ok(DcMagnitudeExtrapolationV1 {
            method: DcSynthesisMethodV1::LowestMeasuredMagnitudeHeld,
            points_used: 1,
            value: magnitudes[0].abs(),
            phase_fit_deg: 0.0,
            group_delay_s: 0.0,
            points_used_phase: 0,
            aliased_steps: 0,
            largest_phase_step_deg: 0.0,
        });
    }
    Ok(DcMagnitudeExtrapolationV1 {
        method: DcSynthesisMethodV1::MagnitudeLinearExtrapolation,
        points_used: count,
        value: intercept,
        phase_fit_deg: 0.0,
        group_delay_s: 0.0,
        points_used_phase: 0,
        aliased_steps: 0,
        largest_phase_step_deg: 0.0,
    })
}

/// Extrapolate the complex DC value of a sampled spectrum by removing the
/// linear delay ramp first.
///
/// The sign of a DC value is not a property of `Re(X(f_min))`: once the
/// measured phase passes 90 deg, `Re(X)` has crossed zero and the previous
/// "sign of the lowest measured real part" rule flips the whole DC gain. On a
/// 0.25 m line `S21` is at -100 deg by 0.25 GHz, so that rule returned a
/// negative gain for a positive one. Fitting `phi(f) = phi_0 - 360*tau*f` and
/// extrapolating `|X|` linearly gives `X(0) = |X(0)| * exp(j*phi_0)`, and a
/// lossless line has `phi_0 = 0` by construction, so reflections land on the
/// correct side of zero without any sign heuristic.
///
/// Returns the recomputable record and the complex DC value. A caller that
/// needs a real DC bin (Hermitian symmetry) takes its real part and must say
/// so; the imaginary part is reported in the record's `phase_fit_deg`.
///
/// This entry point treats the parameter as a reflection coefficient. A through
/// path must go through [`extrapolate_spectrum_at_dc_for_role`], which refuses
/// a fit that lost whole turns instead of writing a negative gain into DC.
pub fn extrapolate_spectrum_at_dc(
    frequencies: &[Hertz],
    values: &[Complex<f64>],
) -> Result<(DcMagnitudeExtrapolationV1, Complex<f64>), CascadeError> {
    extrapolate_spectrum_at_dc_for_role(frequencies, values, DcParameterRoleV1::Reflection)
}

/// [`extrapolate_spectrum_at_dc`] with the physical role of the parameter made
/// explicit, so a through path's DC sign is checked instead of trusted.
pub fn extrapolate_spectrum_at_dc_for_role(
    frequencies: &[Hertz],
    values: &[Complex<f64>],
    role: DcParameterRoleV1,
) -> Result<(DcMagnitudeExtrapolationV1, Complex<f64>), CascadeError> {
    if frequencies.is_empty() || frequencies.len() != values.len() {
        return Err(CascadeError::TooFewSamples);
    }
    if frequencies[0].get() == 0.0 {
        let value = values[0];
        return Ok((
            DcMagnitudeExtrapolationV1 {
                method: DcSynthesisMethodV1::Measured,
                points_used: 0,
                value: value.norm(),
                phase_fit_deg: value.im.atan2(value.re).to_degrees(),
                group_delay_s: 0.0,
                points_used_phase: 0,
                aliased_steps: 0,
                largest_phase_step_deg: 0.0,
            },
            value,
        ));
    }
    let model = fit_dc_linear_model_for_role(frequencies, values, role)?;
    let (phase_intercept_deg, group_delay_s, phase_points) =
        (model.phase_intercept_deg, model.group_delay_s, model.phase_points);
    if model.magnitude_intercept <= 0.0 {
        let held = values[0];
        return Ok((
            DcMagnitudeExtrapolationV1 {
                method: DcSynthesisMethodV1::LowestMeasuredMagnitudeHeld,
                points_used: 1,
                value: held.norm(),
                phase_fit_deg: phase_intercept_deg,
                group_delay_s,
                points_used_phase: phase_points,
                aliased_steps: model.aliased_steps,
                largest_phase_step_deg: model.largest_phase_step_deg,
            },
            Complex::new(held.norm(), 0.0),
        ));
    }
    let dc = model.evaluate(0.0);
    Ok((
        DcMagnitudeExtrapolationV1 {
            method: DcSynthesisMethodV1::LinearPhaseDeembedded,
            points_used: model.magnitude_points,
            value: model.magnitude_intercept,
            phase_fit_deg: phase_intercept_deg,
            group_delay_s,
            points_used_phase: phase_points,
            aliased_steps: model.aliased_steps,
            largest_phase_step_deg: model.largest_phase_step_deg,
        },
        dc,
    ))
}

/// Time-domain impulse response kernel metrics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KernelMetricsV1 {
    pub peak_index: usize,
    pub peak_time_s: f64,
    pub peak_value: f64,
    pub total_energy: f64,
    pub tail_energy_ratio: f64,
    pub precursor_energy_ratio: f64,
    /// True when the caller's grid carried no f = 0 sample and the DC bin was
    /// synthesized from the lowest measured frequency. Callers must surface
    /// this; a synthesized DC bin is never silent.
    pub dc_synthesized: bool,
    /// Frequency of the lowest measured point the synthesized DC bin was
    /// extrapolated from, or 0.0 when the grid already contained f = 0.
    pub dc_source_frequency_hz: f64,
    /// How the DC magnitude was obtained, with the value written into the bin.
    pub dc_magnitude: DcMagnitudeExtrapolationV1,
}

/// Perform one single final FD-to-TD transformation from the loaded voltage
/// transfer function to a discrete time-domain impulse response kernel.
///
/// Origin t=0 is retained at index 0 without trimming, peak shifting,
/// or window phase alignment.
///
/// # Grid contract
///
/// The grid must be uniform and lie on the FFT lattice `f_k = k * df` that the
/// target sample interval implies, i.e. the first point may be any integer
/// multiple of `df` but every point must be an exact multiple of it. A grid
/// that violates either rule is rejected (`NonUniformFrequencyGrid` /
/// `FrequencyGridNotDcAligned`) instead of being silently re-indexed.
///
/// # Missing DC
///
/// Real EDA exports commonly start above 0 Hz: AEDT HFSS 3D Layout sweeps
/// 1–64 GHz by default, so a required f = 0 sample would reject every real
/// scan. When the grid has no f = 0 point, the linear phase
/// `phi(f) = phi_0 - 360*tau*f` is fitted on the lowest measured points and
/// removed, `|X(0)|` is extrapolated linearly, and the DC value is
/// `Re(|X(0)| * exp(j*phi_0))` — see [`extrapolate_spectrum_at_dc`].
///
/// Copying `Re(X(f_min))` instead — the previous rule — is not a DC value on a
/// physically long channel: at 0.05 GHz the measured `S21` of a 0.25 m line is
/// already 20 deg off the real axis, so the DC gain came out 6 % low and the
/// impulse response stopped summing to the measured DC gain. Taking the sign
/// from `Re(X(f_min))` is worse still: past 90 deg of rotation that real part
/// is negative, and the whole DC gain flips. De-embedding the delay makes
/// `phi_0` a property of the network rather than of where the sweep happened to
/// start, so a lossless line lands on `+1` and a reflection lands on the side
/// its DC value actually has.
///
/// The choice, the points used and the value written are reported through
/// [`KernelMetricsV1::dc_magnitude`] so no caller can apply it silently.
pub fn spectrum_to_discrete_kernel(
    frequencies: &[Hertz],
    transfer: &[Complex<f64>],
    target_dt: Seconds,
    apply_raised_cosine_window: bool,
    impulse_length: Option<Seconds>,
) -> Result<(Vec<f64>, KernelMetricsV1), CascadeError> {
    if frequencies.len() < 2 || frequencies.len() != transfer.len() {
        return Err(CascadeError::TooFewSamples);
    }
    if target_dt.get() <= 0.0 {
        return Err(CascadeError::InvalidNyquistGrid);
    }

    let df = frequencies[1].get() - frequencies[0].get();
    if df <= 0.0 {
        return Err(CascadeError::NonUniformFrequencyGrid);
    }
    // Reject non-uniform grids instead of placing samples by array position.
    for window in frequencies.windows(2) {
        let step = window[1].get() - window[0].get();
        if (step - df).abs() > 1e-9 * df.max(1.0) {
            return Err(CascadeError::NonUniformFrequencyGrid);
        }
    }

    let has_dc = frequencies[0].get() == 0.0;
    let first_bin = if has_dc {
        0
    } else {
        let offset = frequencies[0].get() / df;
        let rounded = offset.round();
        if (offset - rounded).abs() > 1e-9 * rounded.max(1.0) {
            return Err(CascadeError::FrequencyGridNotDcAligned);
        }
        rounded as usize
    };

    // N_fft = 1 / (df * dt)
    let n_fft_float = 1.0 / (df * target_dt.get());
    let n_fft = n_fft_float.round() as usize;
    if (n_fft_float - n_fft as f64).abs() > 1e-6 {
        return Err(CascadeError::InvalidNyquistGrid);
    }
    if n_fft < 2 || n_fft % 2 != 0 {
        return Err(CascadeError::InvalidNyquistGrid);
    }
    if n_fft > MAX_DISCRETE_KERNEL_FFT_LENGTH {
        return Err(CascadeError::FftLengthOverflow);
    }

    let one_sided_bins = n_fft / 2 + 1;
    let max_f = frequencies[frequencies.len() - 1].get();

    // Prepare full two-sided spectrum
    let mut full_spectrum = vec![Complex::new(0.0, 0.0); n_fft];

    let dc_magnitude = if has_dc {
        DcMagnitudeExtrapolationV1 {
            method: DcSynthesisMethodV1::Measured,
            points_used: 0,
            value: transfer[0].norm(),
            phase_fit_deg: transfer[0].im.atan2(transfer[0].re).to_degrees(),
            group_delay_s: 0.0,
            points_used_phase: 0,
            aliased_steps: 0,
            largest_phase_step_deg: 0.0,
        }
    } else {
        // Documented DC synthesis: strip the linear delay ramp, extrapolate the
        // magnitude, and project the resulting DC limit onto the real axis for
        // Hermitian symmetry. See the function-level contract for the rationale.
        // The argument is a loaded voltage transfer, a through path, so a
        // negative DC limit is refused rather than written into the bin.
        let (extrapolation, dc) =
            extrapolate_spectrum_at_dc_for_role(frequencies, transfer, DcParameterRoleV1::Transmission)?;
        full_spectrum[0] = Complex::new(dc.re, 0.0);
        extrapolation
    };

    for (k, (&freq, &h_val)) in frequencies.iter().zip(transfer).enumerate() {
        let bin = first_bin + k;
        if bin >= one_sided_bins {
            break;
        }
        let f = freq.get();
        let window = if apply_raised_cosine_window {
            if f <= max_f && max_f > 0.0 {
                0.5 * (1.0 + (std::f64::consts::PI * f / max_f).cos())
            } else {
                0.0
            }
        } else {
            1.0
        };

        let mut val = h_val * window;
        // DC and Nyquist must be purely real for Hermitian symmetry
        if bin == 0 || bin == n_fft / 2 {
            val.im = 0.0;
        }
        full_spectrum[bin] = val;
    }

    // Hermitian conjugate for negative frequencies: X[N - k] = X[k]*
    for k in 1..(n_fft / 2) {
        full_spectrum[n_fft - k] = full_spectrum[k].conj();
    }

    // Execute IFFT
    let mut planner = FftPlanner::new();
    let ifft = planner.plan_fft_inverse(n_fft);
    ifft.process(&mut full_spectrum);

    let scale = 1.0 / (n_fft as f64);
    let raw_kernel = full_spectrum
        .iter()
        .map(|c| {
            if c.im.abs() > 1e-7 * (c.re.abs().max(1.0)) {
                // If residual imaginary component is large, something broke symmetry
            }
            c.re * scale
        })
        .collect::<Vec<_>>();

    // Bounded truncation if impulse_length is requested
    let retained_len = if let Some(len) = impulse_length {
        let samples = (len.get() / target_dt.get()).round() as usize;
        samples.clamp(1, n_fft)
    } else {
        n_fft
    };

    let kernel = raw_kernel[..retained_len].to_vec();

    // Evaluate kernel metrics
    let mut peak_val = 0.0_f64;
    let mut peak_idx = 0;
    let mut total_energy = 0.0_f64;

    for (idx, &val) in kernel.iter().enumerate() {
        let abs_val = val.abs();
        if abs_val > peak_val {
            peak_val = abs_val;
            peak_idx = idx;
        }
        total_energy += val * val;
    }

    let tail_start = retained_len * 3 / 4;
    let mut tail_energy = 0.0_f64;
    for &val in &kernel[tail_start..] {
        tail_energy += val * val;
    }
    let tail_ratio = if total_energy > 0.0 {
        tail_energy / total_energy
    } else {
        0.0
    };

    // Pre-cursor energy evaluated relative to peak
    let mut precursor_energy = 0.0_f64;
    for &val in &kernel[..peak_idx] {
        precursor_energy += val * val;
    }
    let precursor_ratio = if total_energy > 0.0 {
        precursor_energy / total_energy
    } else {
        0.0
    };

    let metrics = KernelMetricsV1 {
        peak_index: peak_idx,
        peak_time_s: peak_idx as f64 * target_dt.get(),
        peak_value: peak_val,
        total_energy,
        tail_energy_ratio: tail_ratio,
        precursor_energy_ratio: precursor_ratio,
        dc_synthesized: !has_dc,
        dc_source_frequency_hz: if has_dc { 0.0 } else { frequencies[0].get() },
        dc_magnitude,
    };

    Ok((kernel, metrics))
}

// ---------------------------------------------------------------------------
// Analytical Fixture Generators for Testing and Verification
// ---------------------------------------------------------------------------

/// Create an ideal lossless Thru 2-port network:
/// S11 = S22 = 0, S21 = S12 = 1.
pub fn create_analytic_thru_network(
    frequencies: &[Hertz],
    reference_impedance: Ohms,
) -> Result<TwoPortSpectrumV1, CascadeError> {
    let one = Complex64::try_new(1.0, 0.0).map_err(|_| CascadeError::NonFiniteCalculation)?;
    let zero = Complex64::try_new(0.0, 0.0).map_err(|_| CascadeError::NonFiniteCalculation)?;
    let sample = TwoPortS {
        s11: zero,
        s12: one,
        s21: one,
        s22: zero,
    };
    let samples = vec![sample; frequencies.len()];
    TwoPortSpectrumV1::try_new(
        "analytic_thru",
        reference_impedance,
        frequencies.to_vec(),
        samples,
    )
}

/// Create an ideal pure-delay 2-port network:
/// S11 = S22 = 0, S21 = S12 = exp(-j * omega * tau).
pub fn create_analytic_delay_network(
    frequencies: &[Hertz],
    reference_impedance: Ohms,
    delay_seconds: f64,
) -> Result<TwoPortSpectrumV1, CascadeError> {
    let zero = Complex64::try_new(0.0, 0.0).map_err(|_| CascadeError::NonFiniteCalculation)?;
    let mut samples = Vec::with_capacity(frequencies.len());
    for &freq in frequencies {
        let omega = 2.0 * std::f64::consts::PI * freq.get();
        let phase = -omega * delay_seconds;
        let trans = Complex64::try_new(phase.cos(), phase.sin())
            .map_err(|_| CascadeError::NonFiniteCalculation)?;
        samples.push(TwoPortS {
            s11: zero,
            s12: trans,
            s21: trans,
            s22: zero,
        });
    }
    TwoPortSpectrumV1::try_new(
        "analytic_delay",
        reference_impedance,
        frequencies.to_vec(),
        samples,
    )
}

/// Create an analytical mismatched transmission line 2-port network:
/// Characterized by characteristic impedance Zc, propagation velocity v, and length L.
///
/// S-parameters relative to reference impedance Z0:
///   theta = omega * L / v
///   Gamma = (Zc - Z0) / (Zc + Z0)
///   D = 1 - Gamma^2 * exp(-2*j*theta)
///   S11 = S22 = Gamma * (1 - exp(-2*j*theta)) / D
///   S21 = S12 = (1 - Gamma^2) * exp(-j*theta) / D
pub fn create_analytic_mismatched_line_network(
    frequencies: &[Hertz],
    reference_impedance: Ohms,
    line_impedance_ohms: f64,
    propagation_velocity_m_per_s: f64,
    length_m: f64,
) -> Result<TwoPortSpectrumV1, CascadeError> {
    let z0 = reference_impedance.get();
    let zc = line_impedance_ohms;
    if zc <= 0.0 || propagation_velocity_m_per_s <= 0.0 || length_m < 0.0 {
        return Err(CascadeError::NonPositiveImpedance);
    }

    let mut samples = Vec::with_capacity(frequencies.len());
    for &freq in frequencies {
        let omega = 2.0 * std::f64::consts::PI * freq.get();
        let theta = omega * length_m / propagation_velocity_m_per_s;
        let cos_t = theta.cos();
        let sin_t = theta.sin();

        // Exact ABCD conversion to S-parameters with reference impedance Z0:
        // Delta = 2*cos(theta) + j*(Zc/Z0 + Z0/Zc)*sin(theta)
        // S11 = S22 = j*(Zc/Z0 - Z0/Zc)*sin(theta) / Delta
        // S21 = S12 = 2 / Delta
        let delta = Complex::new(2.0 * cos_t, (zc / z0 + z0 / zc) * sin_t);
        let s11 = Complex::new(0.0, (zc / z0 - z0 / zc) * sin_t) / delta;
        let s21 = Complex::new(2.0, 0.0) / delta;

        let to_c64 = |c: Complex<f64>| -> Result<Complex64, CascadeError> {
            Complex64::try_new(c.re, c.im).map_err(|_| CascadeError::NonFiniteCalculation)
        };

        samples.push(TwoPortS {
            s11: to_c64(s11)?,
            s12: to_c64(s21)?,
            s21: to_c64(s21)?,
            s22: to_c64(s11)?,
        });
    }

    TwoPortSpectrumV1::try_new(
        "analytic_mismatched_line",
        reference_impedance,
        frequencies.to_vec(),
        samples,
    )
}

/// Create an uncoupled 4-port network consisting of two identical, independent 2-port lines.
/// Line 1 connects Port 1 (TX+) to Port 2 (RX+).
/// Line 2 connects Port 3 (TX-) to Port 4 (RX-).
/// Coupling between the two lines is strictly zero.
pub fn create_analytic_uncoupled_four_port(
    line: TwoPortS,
) -> Result<FourPortS, CascadeError> {
    let zero = Complex64::try_new(0.0, 0.0).map_err(|_| CascadeError::NonFiniteCalculation)?;
    let mut matrix = [[zero; 4]; 4];

    // Port 1 <-> Port 2
    matrix[0][0] = line.s11;
    matrix[0][1] = line.s12;
    matrix[1][0] = line.s21;
    matrix[1][1] = line.s22;

    // Port 3 <-> Port 4
    matrix[2][2] = line.s11;
    matrix[2][3] = line.s12;
    matrix[3][2] = line.s21;
    matrix[3][3] = line.s22;

    // All cross-terms remain strictly zero
    Ok(FourPortS::new(matrix))
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchstoneDataFormat {
    RealImaginary,
    MagnitudeDegrees,
    DecibelsDegrees,
}

/// Parse the Touchstone option line `# [Hz|kHz|MHz|GHz] S [RI|MA|DB] R <z0>`
pub fn parse_touchstone_options(
    text: &str,
) -> Result<(f64, TouchstoneDataFormat, f64), CascadeError> {
    for line in text.lines() {
        let trimmed = line.split('!').next().unwrap_or("").trim();
        if trimmed.starts_with('#') {
            let tokens = trimmed[1..].split_whitespace().collect::<Vec<_>>();
            if tokens.len() < 4 {
                return Err(CascadeError::NonFiniteCalculation);
            }
            let freq_unit = match tokens[0].to_ascii_uppercase().as_str() {
                "HZ" => 1.0,
                "KHZ" => 1.0e3,
                "MHZ" => 1.0e6,
                "GHZ" => 1.0e9,
                _ => return Err(CascadeError::NonFiniteCalculation),
            };
            if !tokens[1].eq_ignore_ascii_case("S") {
                return Err(CascadeError::NonFiniteCalculation);
            }
            let format = match tokens[2].to_ascii_uppercase().as_str() {
                "RI" => TouchstoneDataFormat::RealImaginary,
                "MA" => TouchstoneDataFormat::MagnitudeDegrees,
                "DB" => TouchstoneDataFormat::DecibelsDegrees,
                _ => return Err(CascadeError::NonFiniteCalculation),
            };
            let z0 = if tokens.len() >= 5 && tokens[3].eq_ignore_ascii_case("R") {
                tokens[4]
                    .parse::<f64>()
                    .map_err(|_| CascadeError::NonFiniteCalculation)?
            } else if tokens[3].to_ascii_uppercase().starts_with('R') {
                tokens[3][1..]
                    .parse::<f64>()
                    .map_err(|_| CascadeError::NonFiniteCalculation)?
            } else {
                50.0
            };
            if z0 <= 0.0 || !z0.is_finite() {
                return Err(CascadeError::NonPositiveImpedance);
            }
            return Ok((freq_unit, format, z0));
        }
    }
    // Default if option line is missing: GHz, S, MA, 50 ohms
    Ok((1.0e9, TouchstoneDataFormat::MagnitudeDegrees, 50.0))
}

fn parse_touchstone_complex(
    v1: f64,
    v2: f64,
    format: TouchstoneDataFormat,
) -> Result<Complex64, CascadeError> {
    if !v1.is_finite() || !v2.is_finite() {
        return Err(CascadeError::NonFiniteCalculation);
    }
    let (re, im) = match format {
        TouchstoneDataFormat::RealImaginary => (v1, v2),
        TouchstoneDataFormat::MagnitudeDegrees => {
            let rad = v2.to_radians();
            (v1 * rad.cos(), v1 * rad.sin())
        }
        TouchstoneDataFormat::DecibelsDegrees => {
            let mag = 10.0_f64.powf(v1 / 20.0);
            let rad = v2.to_radians();
            (mag * rad.cos(), mag * rad.sin())
        }
    };
    Complex64::try_new(re, im).map_err(|_| CascadeError::NonFiniteCalculation)
}

/// Parse a Touchstone 2-port (.s2p) file into `TwoPortSpectrumV1`.
pub fn parse_touchstone_2port(
    text: &str,
    name: impl Into<String>,
) -> Result<TwoPortSpectrumV1, CascadeError> {
    let (freq_unit, format, z0) = parse_touchstone_options(text)?;
    let ref_z = Ohms::try_new(z0).map_err(|_| CascadeError::NonPositiveImpedance)?;

    let mut tokens = Vec::new();
    for line in text.lines() {
        let line = line.split('!').next().unwrap_or("").trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        tokens.extend(line.split_whitespace().map(str::to_owned));
    }

    let row_width = 9; // f, s11(2), s21(2), s12(2), s22(2)
    if tokens.is_empty() || tokens.len() % row_width != 0 {
        return Err(CascadeError::TooFewSamples);
    }

    let mut frequencies = Vec::with_capacity(tokens.len() / row_width);
    let mut samples = Vec::with_capacity(tokens.len() / row_width);

    for chunk in tokens.chunks_exact(row_width) {
        let f_val = chunk[0]
            .parse::<f64>()
            .map_err(|_| CascadeError::NonFiniteCalculation)?
            * freq_unit;
        if !f_val.is_finite() || f_val < 0.0 {
            return Err(CascadeError::NonFiniteCalculation);
        }
        let freq = Hertz::try_new(f_val).map_err(|_| CascadeError::NonFiniteCalculation)?;

        let s11 = parse_touchstone_complex(
            chunk[1].parse().map_err(|_| CascadeError::NonFiniteCalculation)?,
            chunk[2].parse().map_err(|_| CascadeError::NonFiniteCalculation)?,
            format,
        )?;
        let s21 = parse_touchstone_complex(
            chunk[3].parse().map_err(|_| CascadeError::NonFiniteCalculation)?,
            chunk[4].parse().map_err(|_| CascadeError::NonFiniteCalculation)?,
            format,
        )?;
        let s12 = parse_touchstone_complex(
            chunk[5].parse().map_err(|_| CascadeError::NonFiniteCalculation)?,
            chunk[6].parse().map_err(|_| CascadeError::NonFiniteCalculation)?,
            format,
        )?;
        let s22 = parse_touchstone_complex(
            chunk[7].parse().map_err(|_| CascadeError::NonFiniteCalculation)?,
            chunk[8].parse().map_err(|_| CascadeError::NonFiniteCalculation)?,
            format,
        )?;

        frequencies.push(freq);
        samples.push(TwoPortS { s11, s12, s21, s22 });
    }

    TwoPortSpectrumV1::try_new(name, ref_z, frequencies, samples)
}

/// Parse a Touchstone 4-port (.s4p) file into reference impedance, frequency vector, and `FourPortS` matrices.
pub fn parse_touchstone_4port(
    text: &str,
) -> Result<(Ohms, Vec<Hertz>, Vec<FourPortS>), CascadeError> {
    let (freq_unit, format, z0) = parse_touchstone_options(text)?;
    let ref_z = Ohms::try_new(z0).map_err(|_| CascadeError::NonPositiveImpedance)?;

    let mut tokens = Vec::new();
    for line in text.lines() {
        let line = line.split('!').next().unwrap_or("").trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        tokens.extend(line.split_whitespace().map(str::to_owned));
    }

    let row_width = 1 + 16 * 2; // 33 tokens: f + 16 complex pairs
    if tokens.is_empty() || tokens.len() % row_width != 0 {
        return Err(CascadeError::TooFewSamples);
    }

    let count = tokens.len() / row_width;
    let mut frequencies = Vec::with_capacity(count);
    let mut samples = Vec::with_capacity(count);

    let zero = Complex64::try_new(0.0, 0.0).map_err(|_| CascadeError::NonFiniteCalculation)?;

    for chunk in tokens.chunks_exact(row_width) {
        let f_val = chunk[0]
            .parse::<f64>()
            .map_err(|_| CascadeError::NonFiniteCalculation)?
            * freq_unit;
        if !f_val.is_finite() || f_val < 0.0 {
            return Err(CascadeError::NonFiniteCalculation);
        }
        let freq = Hertz::try_new(f_val).map_err(|_| CascadeError::NonFiniteCalculation)?;

        let mut mat = [[zero; 4]; 4];
        for row in 0..4 {
            for col in 0..4 {
                let idx = 1 + (row * 4 + col) * 2;
                let val1 = chunk[idx]
                    .parse::<f64>()
                    .map_err(|_| CascadeError::NonFiniteCalculation)?;
                let val2 = chunk[idx + 1]
                    .parse::<f64>()
                    .map_err(|_| CascadeError::NonFiniteCalculation)?;
                mat[row][col] = parse_touchstone_complex(val1, val2, format)?;
            }
        }
        frequencies.push(freq);
        samples.push(FourPortS::new(mat));
    }

    if frequencies.len() < 2 {
        return Err(CascadeError::TooFewSamples);
    }
    for window in frequencies.windows(2) {
        if window[1].get() <= window[0].get() {
            return Err(CascadeError::NonIncreasingFrequency);
        }
    }

    Ok((ref_z, frequencies, samples))
}

/// Differential pair definition consisting of positive and negative 0-indexed port indices.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DifferentialPair {
    pub plus: usize,
    pub minus: usize,
}

impl DifferentialPair {
    pub const fn new(plus: usize, minus: usize) -> Self {
        Self { plus, minus }
    }
}

/// Parse an arbitrary N-port Touchstone file into reference impedance, frequency vector,
/// and flat N*N Complex64 matrices per frequency sample.
pub fn parse_touchstone_nport(
    text: &str,
    num_ports: usize,
) -> Result<(Ohms, Vec<Hertz>, Vec<Vec<Complex64>>), CascadeError> {
    if num_ports == 0 {
        return Err(CascadeError::InvalidPortIndex);
    }
    let (freq_unit, format, z0) = parse_touchstone_options(text)?;
    let ref_z = Ohms::try_new(z0).map_err(|_| CascadeError::NonPositiveImpedance)?;

    let mut tokens = Vec::new();
    for line in text.lines() {
        let line = line.split('!').next().unwrap_or("").trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        tokens.extend(line.split_whitespace().map(str::to_owned));
    }

    let entries_per_point = num_ports * num_ports;
    let row_width = 1 + entries_per_point * 2;
    if tokens.is_empty() || tokens.len() % row_width != 0 {
        return Err(CascadeError::TooFewSamples);
    }

    let count = tokens.len() / row_width;
    let mut frequencies = Vec::with_capacity(count);
    let mut samples = Vec::with_capacity(count);

    for chunk in tokens.chunks_exact(row_width) {
        let f_val = chunk[0]
            .parse::<f64>()
            .map_err(|_| CascadeError::NonFiniteCalculation)?
            * freq_unit;
        if !f_val.is_finite() || f_val < 0.0 {
            return Err(CascadeError::NonFiniteCalculation);
        }
        let freq = Hertz::try_new(f_val).map_err(|_| CascadeError::NonFiniteCalculation)?;

        let mut mat = Vec::with_capacity(entries_per_point);
        for i in 0..entries_per_point {
            let idx = 1 + i * 2;
            let val1 = chunk[idx]
                .parse::<f64>()
                .map_err(|_| CascadeError::NonFiniteCalculation)?;
            let val2 = chunk[idx + 1]
                .parse::<f64>()
                .map_err(|_| CascadeError::NonFiniteCalculation)?;
            mat.push(parse_touchstone_complex(val1, val2, format)?);
        }
        frequencies.push(freq);
        samples.push(mat);
    }

    if frequencies.len() < 2 {
        return Err(CascadeError::TooFewSamples);
    }
    for window in frequencies.windows(2) {
        if window[1].get() <= window[0].get() {
            return Err(CascadeError::NonIncreasingFrequency);
        }
    }

    Ok((ref_z, frequencies, samples))
}

/// Extract a 2-port differential spectrum (Sdd) from an N-port dataset given
/// an input differential pair and an output differential pair.
pub fn extract_differential_two_port_from_nport(
    name: impl Into<String>,
    num_ports: usize,
    samples: &[Vec<Complex64>],
    frequencies: &[Hertz],
    ref_z: Ohms,
    input_pair: DifferentialPair,
    output_pair: DifferentialPair,
) -> Result<TwoPortSpectrumV1, CascadeError> {
    if input_pair.plus >= num_ports
        || input_pair.minus >= num_ports
        || output_pair.plus >= num_ports
        || output_pair.minus >= num_ports
    {
        return Err(CascadeError::InvalidPortIndex);
    }
    if input_pair.plus == input_pair.minus || output_pair.plus == output_pair.minus {
        return Err(CascadeError::DuplicatePortIndex);
    }

    let mut two_port_samples = Vec::with_capacity(samples.len());

    let p1 = input_pair.plus;
    let p2 = input_pair.minus;
    let p3 = output_pair.plus;
    let p4 = output_pair.minus;

    for mat in samples {
        if mat.len() != num_ports * num_ports {
            return Err(CascadeError::TooFewSamples);
        }
        let s = |row: usize, col: usize| -> Complex<f64> {
            let c = mat[row * num_ports + col];
            Complex::new(c.real(), c.imaginary())
        };

        // Mixed-mode Sdd modal transformation
        let sdd11 = (s(p1, p1) - s(p1, p2) - s(p2, p1) + s(p2, p2)) * 0.5;
        let sdd12 = (s(p1, p3) - s(p1, p4) - s(p2, p3) + s(p2, p4)) * 0.5;
        let sdd21 = (s(p3, p1) - s(p3, p2) - s(p4, p1) + s(p4, p2)) * 0.5;
        let sdd22 = (s(p3, p3) - s(p3, p4) - s(p4, p3) + s(p4, p4)) * 0.5;

        let to_c64 = |c: Complex<f64>| -> Result<Complex64, CascadeError> {
            Complex64::try_new(c.re, c.im).map_err(|_| CascadeError::NonFiniteCalculation)
        };

        two_port_samples.push(TwoPortS {
            s11: to_c64(sdd11)?,
            s12: to_c64(sdd12)?,
            s21: to_c64(sdd21)?,
            s22: to_c64(sdd22)?,
        });
    }

    TwoPortSpectrumV1::try_new(name, ref_z, frequencies.to_vec(), two_port_samples)
}

/// Create an analytic coupled crosstalk network (FEXT or NEXT model)
/// where coupling is proportional to coupling coefficient k_x and delay tau.
pub fn create_analytic_coupled_crosstalk_network(
    frequencies: &[Hertz],
    ref_z: Ohms,
    coupling_coeff: f64,
    tau_seconds: f64,
    is_next: bool,
) -> Result<TwoPortSpectrumV1, CascadeError> {
    if !coupling_coeff.is_finite() || !tau_seconds.is_finite() || tau_seconds < 0.0 {
        return Err(CascadeError::NonFiniteCalculation);
    }
    let zero = Complex64::try_new(0.0, 0.0).map_err(|_| CascadeError::NonFiniteCalculation)?;

    let mut samples = Vec::with_capacity(frequencies.len());
    for &freq in frequencies {
        let f = freq.get();
        let omega = 2.0 * std::f64::consts::PI * f;

        let s21_val = if is_next {
            let phase = Complex::new(0.0, -2.0 * omega * tau_seconds).exp();
            let c = Complex::new(coupling_coeff, 0.0) * (Complex::new(1.0, 0.0) - phase) * 0.5;
            Complex64::try_new(c.re, c.im).map_err(|_| CascadeError::NonFiniteCalculation)?
        } else {
            let phase = Complex::new(0.0, -omega * tau_seconds).exp();
            let c = Complex::new(0.0, omega * coupling_coeff * 1e-9) * phase;
            Complex64::try_new(c.re, c.im).map_err(|_| CascadeError::NonFiniteCalculation)?
        };

        samples.push(TwoPortS {
            s11: zero,
            s12: s21_val,
            s21: s21_val,
            s22: zero,
        });
    }

    TwoPortSpectrumV1::try_new("analytic-crosstalk", ref_z, frequencies.to_vec(), samples)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sipi_types::{Hertz, Ohms, Seconds};

    fn make_grid(count: usize, step_hz: f64) -> Vec<Hertz> {
        (0..count)
            .map(|i| Hertz::try_new(i as f64 * step_hz).unwrap())
            .collect()
    }

    /// A 1 Hz grid step with a 1 ps target interval asks for 1e12 complex bins.
    /// The bounded conversion must fail closed before attempting the
    /// allocation instead of exhausting memory.
    #[test]
    fn test_discrete_kernel_rejects_an_unbounded_fft_length() {
        let grid = make_grid(2, 1.0);
        let transfer = vec![Complex::new(1.0, 0.0); grid.len()];
        assert_eq!(
            spectrum_to_discrete_kernel(
                &grid,
                &transfer,
                Seconds::try_new(1.0e-12).unwrap(),
                false,
                None,
            )
            .unwrap_err(),
            CascadeError::FftLengthOverflow
        );
    }

    #[test]
    fn test_analytic_thru_identity() {
        let grid = make_grid(100, 100.0e6);
        let z0 = Ohms::try_new(50.0).unwrap();
        let thru = create_analytic_thru_network(&grid, z0).unwrap();

        let passivity = evaluate_sampled_passivity(&thru).unwrap();
        assert!(passivity.passes_bound);
        assert!((passivity.maximum_singular_value - 1.0).abs() < 1e-12);

        let reciprocity = evaluate_sampled_reciprocity(&thru).unwrap();
        assert!(reciprocity.passes_bound);
        assert_eq!(reciprocity.maximum_difference, 0.0);

        let term = TerminationParamsV1::new(z0, 0.0).unwrap();
        let transfer = calculate_loaded_voltage_transfer(&thru, term, term).unwrap();
        for h in transfer {
            assert!((h.re - 1.0).abs() < 1e-12);
            assert!(h.im.abs() < 1e-12);
        }
    }

    #[test]
    fn test_analytic_delay_cascade_addition() {
        let grid = make_grid(100, 100.0e6);
        let z0 = Ohms::try_new(50.0).unwrap();
        let tau1 = 100.0e-12;
        let tau2 = 250.0e-12;

        let delay1 = create_analytic_delay_network(&grid, z0, tau1).unwrap();
        let delay2 = create_analytic_delay_network(&grid, z0, tau2).unwrap();

        let cascaded = cascade_network_stages("cascade_delays", &[delay1, delay2]).unwrap();
        let expected_tau = tau1 + tau2;

        for (i, (&f, sample)) in grid.iter().zip(cascaded.samples()).enumerate() {
            let omega = 2.0 * std::f64::consts::PI * f.get();
            let phase = -omega * expected_tau;
            let expected = Complex::new(phase.cos(), phase.sin());
            let actual = Complex::new(sample.s21.real(), sample.s21.imaginary());
            assert!(
                (actual - expected).norm() < 1e-12,
                "mismatch at index {i}: actual={actual:?}, expected={expected:?}"
            );
        }
    }

    #[test]
    fn test_uncoupled_four_port_reduces_to_two_port() {
        let _zero = Complex64::try_new(0.0, 0.0).unwrap();
        let s11 = Complex64::try_new(0.1, 0.05).unwrap();
        let s21 = Complex64::try_new(0.8, -0.2).unwrap();
        let line = TwoPortS {
            s11,
            s12: s21,
            s21,
            s22: s11,
        };

        let four_port = create_analytic_uncoupled_four_port(line).unwrap();

        // Standard Touchstone mapping: 1=TX+, 2=RX+, 3=TX-, 4=RX-
        let sdd = four_port_to_differential_two_port(
            four_port,
            PortMapV1::TxPlusRxPlusTxMinusRxMinus,
        )
        .unwrap();

        assert!((sdd.s11.real() - line.s11.real()).abs() < 1e-12);
        assert!((sdd.s11.imaginary() - line.s11.imaginary()).abs() < 1e-12);
        assert!((sdd.s21.real() - line.s21.real()).abs() < 1e-12);
        assert!((sdd.s21.imaginary() - line.s21.imaginary()).abs() < 1e-12);

        let diag = analyze_mixed_mode_components(
            four_port,
            PortMapV1::TxPlusRxPlusTxMinusRxMinus,
        )
        .unwrap();

        // Cross-mode coupling must be zero for uncoupled lines
        assert!(diag.scd21_mag < 1e-12);
        assert!(diag.sdc21_mag < 1e-12);
        assert!(diag.mode_conversion_ratio < 1e-12);
    }

    #[test]
    fn test_mismatched_line_and_loaded_transfer() {
        let grid = make_grid(513, 125.0e6); // 0 to 64 GHz
        let z0 = Ohms::try_new(50.0).unwrap();
        let zc = 75.0; // 75 ohm line in 50 ohm system
        let v = 2.0e8;
        let length = 0.05; // 5 cm

        let line = create_analytic_mismatched_line_network(&grid, z0, zc, v, length).unwrap();
        let passivity = evaluate_sampled_passivity(&line).unwrap();
        assert!(passivity.passes_bound);

        let term_matched = TerminationParamsV1::new(z0, 0.0).unwrap();
        let transfer_matched = calculate_loaded_voltage_transfer(&line, term_matched, term_matched).unwrap();

        // DC transfer for matched line in 50 ohm system with 75 ohm line is 1.0 (since line DC resistance is 0)
        assert!((transfer_matched[0].re - 1.0).abs() < 1e-12);
        assert!(transfer_matched[0].im.abs() < 1e-12);

        // Mismatched load: Rs = 50, Rl = 100
        let rl = Ohms::try_new(100.0).unwrap();
        let term_load = TerminationParamsV1::new(rl, 0.0).unwrap();
        let transfer_mismatch = calculate_loaded_voltage_transfer(&line, term_matched, term_load).unwrap();

        // At DC, voltage divider: Vload / Vhalf_open = 2 * Rl / (Rs + Rl) = 2 * 100 / 150 = 4/3 = 1.3333333333333333
        let expected_dc = 2.0 * 100.0 / (50.0 + 100.0);
        assert!((transfer_mismatch[0].re - expected_dc).abs() < 1e-12);
    }

    #[test]
    fn test_fd_to_td_kernel_delay_peak() {
        let dt = Seconds::try_new(1.953125e-12).unwrap(); // 512 GHz Nyquist (dt = 1.953125 ps)
        let df = 125.0e6; // 125 MHz
        let n_bins = 2049; // 0 to 256 GHz
        let grid = make_grid(n_bins, df);
        let z0 = Ohms::try_new(50.0).unwrap();
        let tau = 250.0e-12; // 250 ps delay -> 250ps / 1.953125ps = 128 samples

        let delay = create_analytic_delay_network(&grid, z0, tau).unwrap();
        let term = TerminationParamsV1::new(z0, 0.0).unwrap();
        let transfer = calculate_loaded_voltage_transfer(&delay, term, term).unwrap();

        let (kernel, metrics) = spectrum_to_discrete_kernel(
            &grid,
            &transfer,
            dt,
            false, // no window
            None,
        )
        .unwrap();

        assert_eq!(metrics.peak_index, 128);
        assert!((metrics.peak_time_s - tau).abs() < 1e-14);
        assert!(kernel[128] > 0.99); // near unity impulse
    }

    #[test]
    fn test_dc_synthesis_keeps_magnitude_instead_of_projecting_phase() {
        // A lossless 1.1 ns line sampled from 0.05 GHz up: every measured S21
        // sits on the unit circle, but the lowest one is already 20 deg off the
        // real axis. Copying its real part (the old rule) would synthesize a DC
        // gain of cos(20 deg) = 0.94 and the impulse response would no longer
        // sum to 1.
        let dt = Seconds::try_new(1.953125e-12).unwrap();
        let df = 125.0e6;
        let tau = 1.1e-9;
        let grid = make_grid(513, df)
            .into_iter()
            .skip(1) // no f = 0 sample: the grid starts at 0.125 GHz
            .collect::<Vec<_>>();
        let z0 = Ohms::try_new(50.0).unwrap();
        let delay = create_analytic_delay_network(&grid, z0, tau).unwrap();
        let term = TerminationParamsV1::new(z0, 0.0).unwrap();
        let transfer = calculate_loaded_voltage_transfer(&delay, term, term).unwrap();

        let lowest_phase_deg = transfer[0].im.atan2(transfer[0].re).to_degrees();
        assert!(lowest_phase_deg.abs() > 10.0, "fixture must be phase-rotated");

        let (kernel, metrics) =
            spectrum_to_discrete_kernel(&grid, &transfer, dt, false, None).unwrap();
        assert!(metrics.dc_synthesized);
        assert_eq!(
            metrics.dc_magnitude.method,
            DcSynthesisMethodV1::LinearPhaseDeembedded
        );
        assert!((metrics.dc_magnitude.value - 1.0).abs() < 1e-9);
        // A lossless line has phi_0 = 0, so the de-embedded DC value is +1.
        assert!(metrics.dc_magnitude.phase_fit_deg.abs() < 1e-3);
        assert!((metrics.dc_magnitude.group_delay_s - tau).abs() < 1e-12);

        let dc_sum = kernel.iter().sum::<f64>();
        assert!(
            (dc_sum - 1.0).abs() < 1e-3,
            "sum of the impulse response {dc_sum} must recover the DC gain, not cos(phi)"
        );
    }

    #[test]
    fn test_dc_synthesis_recovers_the_sign_past_ninety_degrees_of_rotation() {
        // The same lossless line, but sampled from 0.9 GHz where the phase has
        // already passed -135 deg and Re(S21) is negative. Any rule that takes
        // the sign from the lowest measured real part returns -1 for a DC gain
        // of +1, which is the whole channel inverted.
        let dt = Seconds::try_new(1.953125e-12).unwrap();
        let df = 125.0e6;
        let tau = 1.0e-9;
        let start_bin = 3; // 0.375 GHz: -135 deg
        let grid = make_grid(513, df)
            .into_iter()
            .skip(start_bin)
            .collect::<Vec<_>>();
        let z0 = Ohms::try_new(50.0).unwrap();
        let delay = create_analytic_delay_network(&grid, z0, tau).unwrap();
        let term = TerminationParamsV1::new(z0, 0.0).unwrap();
        let transfer = calculate_loaded_voltage_transfer(&delay, term, term).unwrap();

        let lowest_phase_deg = transfer[0].im.atan2(transfer[0].re).to_degrees();
        assert!(
            lowest_phase_deg.abs() > 90.0,
            "fixture must rotate past 90 deg, got {lowest_phase_deg}"
        );
        assert!(transfer[0].re < 0.0, "Re(X) must be negative for this test");

        let (kernel, metrics) =
            spectrum_to_discrete_kernel(&grid, &transfer, dt, false, None).unwrap();
        assert_eq!(
            metrics.dc_magnitude.method,
            DcSynthesisMethodV1::LinearPhaseDeembedded
        );
        assert!(
            metrics.dc_magnitude.phase_fit_deg.abs() < 1e-3,
            "phi_0 must be 0 for a lossless line, got {}",
            metrics.dc_magnitude.phase_fit_deg
        );
        let dc_sum = kernel.iter().sum::<f64>();
        assert!(
            (dc_sum - 1.0).abs() < 1e-3,
            "sum of the impulse response {dc_sum} must be +1, not -1"
        );
    }

    #[test]
    fn test_phase_unwrap_decodes_a_step_above_180_degrees_onto_the_causal_branch() {
        // A lossless line rotating -200 deg per measured point folds to +160
        // deg, so the principal interval alone reports a rising phase: the fit
        // then has a +360/df slope bias and a -360*f_min/df intercept bias.
        // Here f_min = 2.5 GHz and df = 1 GHz, so the folded fit lands on
        // phi_0 = -180 deg with a negative delay — the exact sign flip the
        // causal branch exists to prevent.
        let step_hz = 1.0e9;
        let tau = 200.0 / 360.0 / 1e9;
        let grid = (0..3)
            .map(|index| Hertz::try_new(2.5e9 + index as f64 * step_hz).unwrap())
            .collect::<Vec<_>>();
        let values = grid
            .iter()
            .map(|frequency| {
                let phase = -2.0 * std::f64::consts::PI * tau * frequency.get();
                Complex::new(phase.cos(), phase.sin())
            })
            .collect::<Vec<_>>();

        let model =
            fit_dc_linear_model_for_role(&grid, &values, DcParameterRoleV1::Transmission)
                .expect("the causal branch makes this a passive ramp");
        assert_eq!(model.phase_points, 3);
        assert_eq!(model.aliased_steps, 2);
        assert!(
            (model.largest_phase_step_deg - 200.0).abs() < 1e-9,
            "largest step {} must record the aliased rotation",
            model.largest_phase_step_deg
        );
        assert!(
            (model.group_delay_s - tau).abs() < 1e-15,
            "group delay {} must be +{tau}, not the folded -{}",
            model.group_delay_s,
            tau
        );
        assert!(
            model.phase_intercept_deg.abs() < 1e-9,
            "phi_0 {} must be 0 for a lossless line",
            model.phase_intercept_deg
        );
        assert!(model.magnitude_intercept > 0.0);
    }

    #[test]
    fn test_dc_phase_fit_refuses_a_negative_transmission_dc_gain_when_the_sign_is_ambiguous() {
        // Losing a whole turn per point hides itself: this line truly rotates
        // -400 deg per measured point, which folds to -40 deg, so the fitted
        // delay of 0.111 ns is positive and below the 1/df bound and the alias
        // counter stays at 0. Only phi_0 gives it away — it lands on +180 deg,
        // i.e. a through path with a negative DC transmission coefficient, on a
        // grid (2.5 GHz lowest point, 1 GHz step) where whole turns would flip
        // the sign.
        let step_hz = 1.0e9;
        let tau_measured = 400.0 / 360.0 / 1e9;
        let grid = (0..3)
            .map(|index| Hertz::try_new(2.5e9 + index as f64 * step_hz).unwrap())
            .collect::<Vec<_>>();
        let values = grid
            .iter()
            .map(|frequency| {
                let phase = -2.0 * std::f64::consts::PI * tau_measured * frequency.get();
                Complex::new(phase.cos(), phase.sin())
            })
            .collect::<Vec<_>>();

        let error = fit_dc_linear_model_for_role(&grid, &values, DcParameterRoleV1::Transmission)
            .expect_err("a negative DC transmission coefficient must be refused");
        match error {
            CascadeError::NonCausalDcPhaseFit {
                group_delay_s_bits,
                phase_fit_deg_bits,
                bound_s_bits,
                step_hz_bits,
                first_hz_bits,
                reason,
            } => {
                assert_eq!(reason, DcPhaseFitRejectionV1::NegativeTransmissionDcGain);
                assert_eq!(reason.as_str(), "negative_transmission_dc_gain");
                let group_delay = f64::from_bits(group_delay_s_bits);
                // The refusal must report the fit it actually rejected, not a
                // placeholder: positive, plausible, and wrong.
                assert!((group_delay - 1.0 / 9.0 / 1e9).abs() < 1e-16, "{group_delay}");
                assert!(group_delay > 0.0);
                let intercept = f64::from_bits(phase_fit_deg_bits);
                assert!((intercept.abs() - 180.0).abs() < 1e-9, "{intercept}");
                assert_eq!(f64::from_bits(bound_s_bits), 1.0 / step_hz);
                assert_eq!(f64::from_bits(step_hz_bits), step_hz);
                assert_eq!(f64::from_bits(first_hz_bits), 2.5e9);
            }
            other => panic!("unexpected error: {other}"),
        }

        // A reflection coefficient may be negative at DC; its sign is set by
        // the mismatch, so the same fit must be accepted for S11/S22.
        let reflection = fit_dc_linear_model_for_role(&grid, &values, DcParameterRoleV1::Reflection)
            .expect("reflection parameters carry no DC sign prior");
        assert!(reflection.group_delay_s > 0.0);
    }

    #[test]
    fn test_dc_phase_fit_accepts_a_real_polarity_inversion() {
        // A differential pair crossed in a connector gives S21(0) = -1 with a
        // perfectly ordinary delay. This mirrors the measured probe exactly:
        // tau = 222.222 ps, 1.0 GHz up at a 50 MHz step, phase(1 GHz) = +100 deg.
        // Every step is -18 deg, so nothing is folded; the lowest point sits at
        // 20 whole steps, so a whole-turn shift moves phi_0 by a whole number of
        // turns and cannot change the sign. Refusing this would reject a
        // physically valid channel and regress on the previous round.
        let step_hz = 50e6;
        // 2/9 ns: exactly -80 deg at 1 GHz, so phase(1 GHz) = +100 deg exactly.
        let tau = 2.0 / 9.0 * 1e-9;
        let grid = (0..3)
            .map(|index| Hertz::try_new(1.0e9 + index as f64 * step_hz).unwrap())
            .collect::<Vec<_>>();
        let values = grid
            .iter()
            .map(|frequency| {
                let phase =
                    std::f64::consts::PI - 2.0 * std::f64::consts::PI * tau * frequency.get();
                Complex::new(phase.cos(), phase.sin())
            })
            .collect::<Vec<_>>();
        assert!(
            (values[0].im.atan2(values[0].re).to_degrees() - 100.0).abs() < 1e-6,
            "fixture must mirror the probe: phase(1 GHz) = +100 deg"
        );
        let model = fit_dc_linear_model_for_role(&grid, &values, DcParameterRoleV1::Transmission)
            .expect("a polarity inversion whose sign survives the turn lattice is physical");
        assert_eq!(model.aliased_steps, 0);
        assert!(
            (model.phase_intercept_deg.abs() - 180.0).abs() < 1e-6,
            "phi_0 {} must be a half turn",
            model.phase_intercept_deg
        );
        assert!(
            (model.group_delay_s - tau).abs() < 1e-18,
            "group delay {} must stay {tau}",
            model.group_delay_s
        );
        let dc = model.evaluate(0.0);
        assert!(
            (dc.re + 1.0).abs() < 1e-9 && dc.im.abs() < 1e-9,
            "DC value {dc:?} must be -1"
        );

        // A whole-turn alias is indistinguishable on this grid, but here it is
        // harmless: phi_0 moves by -360*m*20, a whole number of turns.
        assert!(dc_sign_survives_the_turn_lattice(1.0e9, 50e6));
        assert!(!dc_sign_survives_the_turn_lattice(0.75e9, 0.5e9));
    }

    #[test]
    fn test_the_turn_lattice_not_the_alias_counter_decides_the_dc_sign() {
        // The real ADS channel decimated to a 1 GHz step from 2.5 GHz truly
        // rotates -400 deg per point. Folding that into (-180, 180] gives
        // -40 deg, so `aliased_steps` stays 0 and the causal branch is never
        // exercised — yet phi_0 lands on +179.999 deg and the DC gain comes out
        // negative. A rule keyed on `aliased_steps > 0` would accept that -0.9619
        // bin and let the D1e defect back in. The discriminator has to be the
        // turn lattice: 2.5 GHz at a 1 GHz step is 2.5 steps, so a whole turn
        // moves phi_0 by a half turn and flips the sign.
        let step_hz = 1.0e9;
        let tau_measured = 400.0 / 360.0 / 1e9;
        let grid = (0..3)
            .map(|index| Hertz::try_new(2.5e9 + index as f64 * step_hz).unwrap())
            .collect::<Vec<_>>();
        let values = grid
            .iter()
            .map(|frequency| {
                let phase = -2.0 * std::f64::consts::PI * tau_measured * frequency.get();
                Complex::new(phase.cos(), phase.sin())
            })
            .collect::<Vec<_>>();
        // Confirm the trap this test guards: the counter says nothing is aliased.
        let fit = fit_linear_phase(&grid, &values);
        assert_eq!(fit.aliased_steps, 0, "the folded step is only -40 deg");
        assert!(
            fit.phase_intercept_deg.to_radians().cos() < -0.99,
            "phi_0 {} is a half turn",
            fit.phase_intercept_deg
        );
        assert!(!dc_sign_survives_the_turn_lattice(2.5e9, step_hz));
        assert!(
            fit_dc_linear_model_for_role(&grid, &values, DcParameterRoleV1::Transmission).is_err(),
            "an ambiguous sign must be refused even though aliased_steps is 0"
        );
    }

    #[test]
    fn test_dc_phase_fit_validate_is_a_defensive_net_behind_the_causal_unwrap() {
        // The two delay checks cannot be reached through `fit_linear_phase`:
        // the causal branch folds every step into (-360, 0], so a fit through
        // it always has tau >= 0 and tau <= one turn per measured step. They
        // exist so a caller that feeds an already-unwrapped ramp, or a
        // numerical edge, still fails closed instead of writing a DC bin. Both
        // are therefore exercised on the fit directly.
        let step_hz = 1.0e9;
        let negative = PhaseFitV1 {
            phase_intercept_deg: 10.0,
            group_delay_s: -0.5e-9,
            points_used: 3,
            first_frequency_hz: 2.5e9,
            aliased_steps: 0,
            largest_step_deg: 180.0,
        };
        let error = negative
            .validate(step_hz, DcParameterRoleV1::Reflection)
            .expect_err("an advancing phase is not passive");
        assert!(
            matches!(
                error,
                CascadeError::NonCausalDcPhaseFit {
                    reason: DcPhaseFitRejectionV1::NegativeGroupDelay,
                    ..
                }
            ),
            "{error}"
        );

        let too_long = PhaseFitV1 {
            phase_intercept_deg: 10.0,
            group_delay_s: 2.5 / step_hz,
            points_used: 3,
            first_frequency_hz: 2.5e9,
            aliased_steps: 0,
            largest_step_deg: 360.0,
        };
        let error = too_long
            .validate(step_hz, DcParameterRoleV1::Reflection)
            .expect_err("more than one turn per measured step is not representable");
        assert!(
            matches!(
                error,
                CascadeError::NonCausalDcPhaseFit {
                    reason: DcPhaseFitRejectionV1::GroupDelayBeyondBound,
                    ..
                }
            ),
            "{error}"
        );

        // Exactly one turn per step is the edge the causal branch can express.
        let at_bound = PhaseFitV1 {
            group_delay_s: 1.0 / step_hz,
            ..too_long
        };
        assert!(at_bound.validate(step_hz, DcParameterRoleV1::Reflection).is_ok());

        // A single measured point cannot define a slope, so it is never judged.
        let one_point = PhaseFitV1 {
            points_used: 1,
            ..negative
        };
        assert!(one_point.validate(step_hz, DcParameterRoleV1::Reflection).is_ok());
    }

    #[test]
    fn test_group_delay_bound_message_blames_the_step_not_the_channel() {
        // A 50 ns cable swept at 0.5 GHz steps is an ordinary measurement; the
        // bound is one turn per step (2 ns), so it is refused. The message must
        // say the grid is too coarse and name the step that would work, instead
        // of reading like a defect in the channel.
        let step_hz = 0.5e9;
        let fit = PhaseFitV1 {
            phase_intercept_deg: -60.0,
            group_delay_s: 50e-9,
            points_used: 3,
            first_frequency_hz: 1.0e9,
            aliased_steps: 1,
            largest_step_deg: 360.0,
        };
        let message = fit
            .validate(step_hz, DcParameterRoleV1::Reflection)
            .expect_err("50 ns exceeds one turn at 0.5 GHz")
            .to_string();
        assert!(message.contains("group_delay_beyond_bound"), "{message}");
        assert!(
            message.contains("measured step of 500000000 Hz"),
            "the message must name the measured step: {message}"
        );
        assert!(
            message.contains("one turn (2 ns)"),
            "the message must state the bound the step allows: {message}"
        );
        assert!(
            message.contains("cannot resolve a 50 ns channel"),
            "the message must name the delay it could not resolve: {message}"
        );
        assert!(
            message.contains("the grid is too coarse for the delay, not the channel at fault"),
            "the message must say the fault is the grid: {message}"
        );
        assert!(
            message.contains("below 20000000 Hz"),
            "the message must name the step that would resolve it: {message}"
        );
    }

    #[test]
    fn test_dc_model_reconstructs_the_phasor_below_the_measured_band() {
        // Zero-order holding S(f_min) at 0.5 GHz is a different phasor: on a
        // 1 ns line the hold point sits at -180 deg while the truth is near
        // +180 deg. The de-delayed model has to land on the real phasor.
        let df = 125.0e6;
        let tau = 1.0e-9;
        let z0 = Ohms::try_new(50.0).unwrap();
        let grid = make_grid(513, df)
            .into_iter()
            .skip(8) // measured band starts at 1 GHz
            .collect::<Vec<_>>();
        let delay = create_analytic_delay_network(&grid, z0, tau).unwrap();
        let term = TerminationParamsV1::new(z0, 0.0).unwrap();
        let transfer = calculate_loaded_voltage_transfer(&delay, term, term).unwrap();

        let (record, dc) = extrapolate_spectrum_at_dc(&grid, &transfer).unwrap();
        assert_eq!(record.method, DcSynthesisMethodV1::LinearPhaseDeembedded);
        assert!((record.group_delay_s - tau).abs() < 1e-12);
        assert!(record.phase_fit_deg.abs() < 1e-3);
        assert!((dc.re - 1.0).abs() < 1e-3);
        assert!(dc.im.abs() < 1e-3);

        let model = fit_dc_linear_model(&grid, &transfer).unwrap();
        let at_half = model.evaluate(0.5e9);
        // A matched lossless delay has H(f) = exp(-j*2*pi*f*tau) exactly.
        let truth = {
            let phase = -2.0 * std::f64::consts::PI * 0.5e9 * tau;
            Complex::new(phase.cos(), phase.sin())
        };
        assert!(
            (at_half.re - truth.re).abs() < 1e-3 && (at_half.im - truth.im).abs() < 1e-3,
            "model at 0.5 GHz {at_half:?} must match the measured phasor {truth:?}"
        );
        // The hold point is a different phasor, which is why this matters.
        assert!((transfer[0].re - truth.re).abs() > 1.0);
    }

    #[test]
    fn test_dc_magnitude_extrapolation_is_recomputable_from_its_points() {
        let grid = make_grid(4, 0.05e9).into_iter().skip(1).collect::<Vec<_>>();
        let magnitudes = [0.90_f64, 0.88, 0.86];
        let extrapolation = extrapolate_magnitude_at_dc(&grid, &magnitudes).unwrap();
        assert_eq!(
            extrapolation.method,
            DcSynthesisMethodV1::MagnitudeLinearExtrapolation
        );
        assert_eq!(extrapolation.points_used, 3);
        // Linear in f/f0 through the three lowest points, evaluated at f = 0.
        let x = [1.0_f64, 2.0, 3.0];
        let n = 3.0;
        let (sx, sy) = (x.iter().sum::<f64>(), magnitudes.iter().sum::<f64>());
        let sxx = x.iter().map(|v| v * v).sum::<f64>();
        let sxy = x.iter().zip(magnitudes).map(|(v, m)| v * m).sum::<f64>();
        let expected = (sy * sxx - sx * sxy) / (n * sxx - sx * sx);
        assert!((extrapolation.value - expected).abs() < 1e-12);
        assert!((extrapolation.value - 0.92).abs() < 1e-12);
    }

    #[test]
    fn test_dc_magnitude_extrapolation_holds_a_rising_curve_instead_of_going_negative() {
        // A notch just above the sweep start makes the local slope rise steeply
        // with frequency, so the line extrapolates below zero; inventing a
        // negative DC gain is worse than holding the lowest measured magnitude.
        let grid = make_grid(4, 0.05e9).into_iter().skip(1).collect::<Vec<_>>();
        let magnitudes = [0.010_f64, 0.030, 0.060];
        let extrapolation = extrapolate_magnitude_at_dc(&grid, &magnitudes).unwrap();
        assert_eq!(
            extrapolation.method,
            DcSynthesisMethodV1::LowestMeasuredMagnitudeHeld
        );
        assert_eq!(extrapolation.points_used, 1);
        assert_eq!(extrapolation.value, 0.010);
    }

    #[test]
    fn test_dc_magnitude_extrapolation_reports_a_measured_dc_bin() {
        let grid = make_grid(4, 0.05e9);
        let magnitudes = [0.5_f64, 0.4, 0.3, 0.2];
        let extrapolation = extrapolate_magnitude_at_dc(&grid, &magnitudes).unwrap();
        assert_eq!(extrapolation.method, DcSynthesisMethodV1::Measured);
        assert_eq!(extrapolation.points_used, 0);
        assert_eq!(extrapolation.value, 0.5);
    }

    #[test]
    fn test_parse_touchstone_2port_formats() {
        let s2p_ri = "# GHz S RI R 50\n\
                      0.0  0.0 0.0  1.0 0.0  1.0 0.0  0.0 0.0\n\
                      1.0  0.0 0.0  0.0 -1.0 0.0 -1.0 0.0 0.0\n";
        let net_ri = parse_touchstone_2port(s2p_ri, "test_ri").unwrap();
        assert_eq!(net_ri.frequencies().len(), 2);
        assert_eq!(net_ri.reference_impedance().get(), 50.0);
        assert_eq!(net_ri.samples()[0].s21.real(), 1.0);
        assert_eq!(net_ri.samples()[0].s21.imaginary(), 0.0);
        assert_eq!(net_ri.samples()[1].s21.real(), 0.0);
        assert_eq!(net_ri.samples()[1].s21.imaginary(), -1.0);

        let s2p_db = "# MHz S DB R 75\n\
                      ! comment line\n\
                      100  0 0  -6 90  -6 90  0 0\n\
                      200  0 0  -20 180 -20 180 0 0\n";
        let net_db = parse_touchstone_2port(s2p_db, "test_db").unwrap();
        assert_eq!(net_db.frequencies().len(), 2);
        assert_eq!(net_db.reference_impedance().get(), 75.0);
        assert_eq!(net_db.frequencies()[0].get(), 100.0e6);
        assert_eq!(net_db.frequencies()[1].get(), 200.0e6);
        // -6 dB approx 0.501187, 90 deg -> real near 0, imag near 0.501187
        assert!((net_db.samples()[0].s21.real()).abs() < 1e-6);
        assert!((net_db.samples()[0].s21.imaginary() - 0.501187).abs() < 1e-4);
    }

    #[test]
    fn test_full_cascade_tx_fixture_channel_s4p_rx_fixture() {
        // Construct a representative 3-stage cascade:
        // Stage 1: TX package/fixture (small delay 20 ps + slight loss)
        // Stage 2: Channel S4P (differential pair line with 200 ps delay, 75 ohm diff)
        // Stage 3: RX package/fixture (small delay 30 ps + slight loss)
        let dt = Seconds::try_new(1.953125e-12).unwrap();
        let df = 125.0e6;
        let n_bins = 2049;
        let grid = make_grid(n_bins, df);
        let z0 = Ohms::try_new(50.0).unwrap();

        // Stage 1: TX fixture (20 ps delay)
        let tx_fixture = create_analytic_delay_network(&grid, z0, 20.0e-12).unwrap();

        // Stage 2: Channel (represented as uncoupled 4-port, 200 ps delay)
        let zero = Complex64::try_new(0.0, 0.0).unwrap();
        let mut channel_2port_samples = Vec::with_capacity(n_bins);
        for &freq in &grid {
            let omega = 2.0 * std::f64::consts::PI * freq.get();
            let phase = -omega * 200.0e-12;
            let trans = Complex64::try_new(phase.cos(), phase.sin()).unwrap();
            channel_2port_samples.push(TwoPortS {
                s11: zero,
                s12: trans,
                s21: trans,
                s22: zero,
            });
        }
        let channel_2port = TwoPortSpectrumV1::try_new("channel_2port", z0, grid.clone(), channel_2port_samples).unwrap();

        // Stage 3: RX fixture (30 ps delay)
        let rx_fixture = create_analytic_delay_network(&grid, z0, 30.0e-12).unwrap();

        // Full cascade
        let total_network = cascade_network_stages(
            "total_link",
            &[tx_fixture, channel_2port, rx_fixture],
        )
        .unwrap();

        assert_eq!(total_network.samples().len(), n_bins);

        // Total delay = 20 ps + 200 ps + 30 ps = 250 ps
        // 250 ps / 1.953125 ps = exactly 128 sample points!
        let term = TerminationParamsV1::new(z0, 0.0).unwrap();
        let transfer = calculate_loaded_voltage_transfer(&total_network, term, term).unwrap();

        let (kernel, metrics) = spectrum_to_discrete_kernel(
            &grid,
            &transfer,
            dt,
            false,
            None,
        )
        .unwrap();

        assert_eq!(metrics.peak_index, 128);
        assert!((metrics.peak_time_s - 250.0e-12).abs() < 1e-14);
        assert!(kernel[128] > 0.99);
    }

    #[test]
    fn test_parse_touchstone_nport_8port_and_crosstalk_extraction() {
        // Generate an S8P Touchstone text with 2 frequency points
        // 8 ports -> 64 complex pairs -> 128 values per row
        let mut s8p_text = String::from("# GHz S RI R 50\n");
        for f_ghz in [1.0, 2.0] {
            s8p_text.push_str(&format!("{f_ghz:.1}"));
            for row in 0..8 {
                for col in 0..8 {
                    // Put a small non-zero coupling between port 4 and port 1 (aggressor to victim)
                    if (row == 1 && col == 4) || (row == 4 && col == 1) {
                        s8p_text.push_str(" 0.05 0.01");
                    } else if row == col {
                        s8p_text.push_str(" 0.00 0.00");
                    } else if (row == 1 && col == 0) || (row == 0 && col == 1) {
                        s8p_text.push_str(" 0.90 0.00");
                    } else {
                        s8p_text.push_str(" 0.00 0.00");
                    }
                }
            }
            s8p_text.push('\n');
        }

        let (z0, freqs, samples) = parse_touchstone_nport(&s8p_text, 8).unwrap();
        assert_eq!(z0.get(), 50.0);
        assert_eq!(freqs.len(), 2);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].len(), 64);

        // Extract victim pair: input pair [0, 2], output pair [1, 3]
        let vic_in = DifferentialPair::new(0, 2);
        let vic_out = DifferentialPair::new(1, 3);
        let victim_sdd = extract_differential_two_port_from_nport(
            "victim-thru",
            8,
            &samples,
            &freqs,
            z0,
            vic_in,
            vic_out,
        )
        .unwrap();
        assert_eq!(victim_sdd.samples().len(), 2);
        assert!((victim_sdd.samples()[0].s21.real() - 0.45).abs() < 1e-12);

        // Extract FEXT pair: aggressor input pair [4, 6], victim output pair [1, 3]
        let agg_in = DifferentialPair::new(4, 6);
        let fext_sdd = extract_differential_two_port_from_nport(
            "aggressor-fext",
            8,
            &samples,
            &freqs,
            z0,
            agg_in,
            vic_out,
        )
        .unwrap();
        assert_eq!(fext_sdd.samples().len(), 2);
        assert!((fext_sdd.samples()[0].s21.real() - 0.025).abs() < 1e-12);
    }

    #[test]
    fn test_analytic_coupled_crosstalk_network_fext_and_next() {
        let grid = make_grid(100, 100.0e6);
        let z0 = Ohms::try_new(50.0).unwrap();

        let fext = create_analytic_coupled_crosstalk_network(&grid, z0, 0.05, 200.0e-12, false).unwrap();
        assert_eq!(fext.samples().len(), 100);
        // At DC (f=0), FEXT is zero
        assert_eq!(fext.samples()[0].s21.real(), 0.0);
        assert_eq!(fext.samples()[0].s21.imaginary(), 0.0);
        // At high frequency, FEXT magnitude increases
        assert!(fext.samples()[99].s21.imaginary().abs() > 0.0);

        let next = create_analytic_coupled_crosstalk_network(&grid, z0, 0.08, 200.0e-12, true).unwrap();
        assert_eq!(next.samples().len(), 100);
        // At DC (f=0), NEXT is zero
        assert_eq!(next.samples()[0].s21.real(), 0.0);
        assert_eq!(next.samples()[0].s21.imaginary(), 0.0);
    }

    #[test]
    fn test_loaded_transfer_source_capacitance_matches_exact_abcd() {
        let freqs: Vec<Hertz> = [0.0, 1.0e9, 10.0e9, 50.0e9, 200.0e9, 1.0e12]
            .into_iter()
            .map(|f| Hertz::try_new(f).unwrap())
            .collect();
        let z0 = Ohms::try_new(50.0).unwrap();
        let zc = 75.0_f64;
        let v = 200.0e6_f64;
        let len = 0.05_f64;
        let line = create_analytic_mismatched_line_network(&freqs, z0, zc, v, len).unwrap();

        for (rs, rl, cs, cl) in [
            (50.0, 50.0, 0.2e-12, 0.0),
            (35.0, 90.0, 0.2e-12, 0.0),
            (35.0, 90.0, 0.2e-12, 0.3e-12),
        ] {
            let source = TerminationParamsV1::new(Ohms::try_new(rs).unwrap(), cs).unwrap();
            let load = TerminationParamsV1::new(Ohms::try_new(rl).unwrap(), cl).unwrap();
            let actual = calculate_loaded_voltage_transfer(&line, source, load).unwrap();
            for (&f, &h) in freqs.iter().zip(&actual) {
                let w = 2.0 * std::f64::consts::PI * f.get();
                let theta = w * len / v;
                let a = Complex::new(theta.cos(), 0.0);
                let b = Complex::new(0.0, zc * theta.sin());
                let c = Complex::new(0.0, theta.sin() / zc);
                let ys = Complex::new(1.0 / rs, w * cs);
                let yl = Complex::new(1.0 / rl, w * cl);
                let expected = Complex::new(2.0 / rs, 0.0) / (c + a * yl + ys * (a + b * yl));
                assert!(
                    (h - expected).norm() < 1.0e-12,
                    "rs={rs}, rl={rl}, cs={cs}, cl={cl}, f={}: got {h}, expected {expected}",
                    f.get()
                );
            }
            // High-frequency limit with Cs > 0 must strictly decay toward zero (no spurious zero)
            assert!(actual.last().unwrap().norm() < 0.05);
        }
    }
}
