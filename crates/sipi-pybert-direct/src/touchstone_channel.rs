#![forbid(unsafe_code)]

//! Explicit Touchstone and cascaded S-parameter network channel boundary.
//!
//! This module accepts single or cascaded S-parameter networks (Touchstone files,
//! inline Touchstone content, or analytical network fixtures), applies typed
//! port mappings, runs grid and passivity/reciprocity diagnostics, computes the
//! exact frequency-domain loaded voltage transfer function with terminations,
//! executes a single final FD-to-TD IFFT, and feeds the resulting impulse response
//! into the native link stages.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sipi_channel::{
    DelayVfConfigV1, KernelMetricsV1, PortMapV1, TerminationParamsV1, TwoPortSpectrumV1,
    assess_frequency_grid_coverage, calculate_loaded_voltage_transfer, cascade_network_stages,
    create_analytic_coupled_crosstalk_network, create_analytic_delay_network,
    create_analytic_mismatched_line_network, create_analytic_thru_network,
    evaluate_sampled_passivity, evaluate_sampled_reciprocity, fit_delay_vf_scalar_v1,
    four_port_to_differential_two_port, parse_touchstone_2port, parse_touchstone_4port,
    spectrum_to_discrete_kernel,
};
use sipi_types::{Hertz as SipiHertz, Ohms as SipiOhms, Seconds as SipiSeconds};

use crate::{
    ChannelInputV1, ChannelResponseV1, DirectRunError, DirectRunReport, ModulationV1,
    NativeSimulationError, Ohms, PatternV1, Seconds, SimulationInputV1, simulate_native_v1,
    strict_simulation_input_json, write_simulation_artifacts_with_schema_and_backend,
};

/// Largest measured S21 phase rotation per interpolation segment that is
/// treated as benign. Above it `resampling` emits an explicit warning, because
/// the chord-vs-arc magnitude deficit of complex linear interpolation becomes
/// comparable to the tolerances this path is held to.
const MAX_PHASE_STEP_DEG: f64 = 10.0;

pub const TOUCHSTONE_CHANNEL_POLICY_V1: &str = "touchstone-network-v1";
pub const IDEM_STATE_SPACE_POLICY_V1: &str = "idem-state-space-v1";
pub const TOUCHSTONE_RESULT_SCHEMA_V1: &str = "sipi.channel.touchstone-result.v1";

fn invalid(message: impl Into<String>) -> DirectRunError {
    DirectRunError::Json(format!("touchstone network channel: {}", message.into()))
}

/// Interpolate one complex sample between two measured neighbours.
///
/// Inside `(-180°, 180°]` of rotation the phasor is interpolated along the
/// chord, which is the documented behaviour and what the chord-attenuation
/// warning describes.
///
/// Beyond 180° the chord is not merely attenuated, it crosses to the wrong side
/// of the origin: walking the straight line between `0.956∠-40°` and
/// `0.954∠-240°` passes through `0.166∠139°`, so a grid point halfway between
/// two measured rows lands 15 dB low and 180° out of phase. That is exactly
/// what a coarse decimation of a long channel does — the real ADS channel
/// decimated to a 0.5 GHz step rotates 200° per point. There the phasor is
/// interpolated along its arc instead (magnitude linear, phase linear), using
/// the same causal unwrap as the DC fit: a passive network's phase falls with
/// frequency, so a positive principal step is the aliased image of a step in
/// `(-360, -180)`.
fn interpolate_complex(
    a: sipi_types::Complex64,
    b: sipi_types::Complex64,
    t: f64,
) -> sipi_types::Complex64 {
    let chord = |a: sipi_types::Complex64, b: sipi_types::Complex64, t: f64| {
        sipi_types::Complex64::try_new(
            a.real() + (b.real() - a.real()) * t,
            a.imaginary() + (b.imaginary() - a.imaginary()) * t,
        )
        .expect("linear interpolation of finite measured values stays finite")
    };
    let phase_a = a.imaginary().atan2(a.real());
    let phase_b = b.imaginary().atan2(b.real());
    let mut step = phase_b - phase_a;
    while step > std::f64::consts::PI {
        step -= 2.0 * std::f64::consts::PI;
    }
    while step <= -std::f64::consts::PI {
        step += 2.0 * std::f64::consts::PI;
    }
    if step > 0.0 {
        step -= 2.0 * std::f64::consts::PI;
    }
    if step >= -std::f64::consts::PI {
        return chord(a, b, t);
    }
    let phase = phase_a + step * t;
    let magnitude_a = a.real().hypot(a.imaginary());
    let magnitude_b = b.real().hypot(b.imaginary());
    let magnitude = magnitude_a + (magnitude_b - magnitude_a) * t;
    sipi_types::Complex64::try_new(magnitude * phase.cos(), magnitude * phase.sin())
        .expect("arc interpolation of finite measured values stays finite")
}

/// S11, S12, S21, S22 — the physical role each parameter plays when its DC
/// limit is extrapolated. A reflection coefficient may be negative at DC and
/// its sign carries no information. A through path may also be negative at DC
/// (a crossed differential pair, a reversed transformer), so the sign is only
/// treated as a lost-turn signature when the whole-turn lattice of the grid can
/// flip it — i.e. when the lowest measured frequency is not a whole multiple of
/// the measured step; see `PhaseFitV1::validate`.
const DC_PARAMETER_ROLES: [sipi_channel::DcParameterRoleV1; 4] = [
    sipi_channel::DcParameterRoleV1::Reflection,
    sipi_channel::DcParameterRoleV1::Transmission,
    sipi_channel::DcParameterRoleV1::Transmission,
    sipi_channel::DcParameterRoleV1::Reflection,
];

const DC_PARAMETER_NAMES: [&str; 4] = ["s11", "s12", "s21", "s22"];

/// Everything needed to write a refusal record when the DC bin cannot be
/// synthesized honestly.
///
/// The run must not continue: a DC bin that carries the wrong sign flips the
/// whole channel, and there is no in-band signal that would reveal it. The
/// caller writes this record as `meta.json` and exits non-zero.
#[derive(Debug)]
struct DcSynthesisRefusalV1 {
    stage_name: String,
    parameter: &'static str,
    source_frequency_hz: f64,
    measured_step_hz: f64,
    measured_rows: usize,
    cause: String,
}

impl DcSynthesisRefusalV1 {
    fn diagnostic(&self) -> Value {
        json!({
            "schema": "sipi.channel.dc-synthesis-refusal.v1",
            "channel_policy": TOUCHSTONE_CHANNEL_POLICY_V1,
            "status": "refused",
            "dc_bin_synthesized": false,
            "stage": self.stage_name,
            "parameter": self.parameter,
            "source_frequency_hz": self.source_frequency_hz,
            // The grid the fit saw, so the reader can check the bound himself:
            // one turn per measured step is 1/measured_step_hz seconds.
            "measured_step_hz": self.measured_step_hz,
            "measured_rows": self.measured_rows,
            "cause": self.cause,
            "rule": "a DC bin is written only when the de-delayed phase fit is the ramp of a passive \
                     network: group delay >= 0, group delay <= one turn per measured step (1/step \
                     seconds, a property of the grid rather than of the channel), and, for a through \
                     path, a DC limit that is not negative unless a polarity inversion is \
                     distinguishable from a lost whole turn. That last test is the whole-turn \
                     lattice: a whole turn shifts phi_0 by 360 deg times f_min/step, so when f_min \
                     is a whole multiple of the step every alias moves the intercept by whole turns, \
                     the measured sign stands, and a negative DC transmission is written; otherwise \
                     some alias crosses the real axis, the sign is a coin flip, and the run is \
                     refused. A negative DC transmission is physical (a crossed differential pair, a \
                     reversed transformer); it is only treated as a lost-turn signature when the \
                     lattice can flip it.",
            "remedy": "supply a denser sweep (a measured step below 180 deg of phase rotation, or \
                       short enough that the delay is below one turn per step), or provide a measured \
                       f = 0 row",
        })
    }
}

/// Failure of one stage's resampling, split so a refused DC bin can be told
/// apart from an ordinary input error and reported as such.
#[derive(Debug)]
enum StageResampleErrorV1 {
    /// The DC bin could not be synthesized honestly; the run must not continue.
    DcRefused(DcSynthesisRefusalV1),
    Other(DirectRunError),
}

impl From<StageResampleErrorV1> for DirectRunError {
    fn from(error: StageResampleErrorV1) -> Self {
        match error {
            StageResampleErrorV1::DcRefused(refusal) => invalid(format!(
                "DC synthesis refused for {} on stage '{}': {}",
                refusal.parameter, refusal.stage_name, refusal.cause
            )),
            StageResampleErrorV1::Other(error) => error,
        }
    }
}

/// Write the refusal record into the output directory that the CLI already
/// claimed for this run, then return the error that makes the CLI exit 2.
///
/// The artifacts of a refused run are deliberately minimal: `request.json` is
/// written by the CLI before the route runs, and `meta.json` here says what was
/// refused and why. No waveforms, no impulse response, no receipt — a partial
/// run must not look like a finished one.
fn refuse_dc_synthesis(
    output_dir: &Path,
    refusal: &DcSynthesisRefusalV1,
) -> DirectRunError {
    let meta_path = output_dir.join("meta.json");
    let bytes = serde_json::to_vec_pretty(&refusal.diagnostic())
        .expect("refusal record is serializable");
    if let Err(error) = fs::write(&meta_path, bytes) {
        return invalid(format!(
            "DC synthesis refused ({} on {}.{}), and the refusal record could not be written: {error}",
            refusal.cause, refusal.stage_name, refusal.parameter
        ));
    }
    invalid(format!(
        "DC synthesis refused for {}: {} — meta.json records dc_bin_synthesized: false",
        refusal.parameter, refusal.cause
    ))
}

fn resource_limit() -> DirectRunError {
    NativeSimulationError::ResourceLimitExceeded.into()
}

/// Typed specification of a single network stage in a cascade.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TouchstoneStageSpecV1 {
    pub name: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub file_content: Option<String>,
    #[serde(default)]
    pub port_map: Option<String>,
    #[serde(default)]
    pub delay_seconds: Option<f64>,
    #[serde(default)]
    pub line_impedance_ohms: Option<f64>,
    #[serde(default)]
    pub propagation_velocity_m_per_s: Option<f64>,
    #[serde(default)]
    pub length_m: Option<f64>,
}

/// Request parameters for the Touchstone network channel.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TouchstoneNetworkChannelConfigV1 {
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub file_content: Option<String>,
    #[serde(default)]
    pub port_map: Option<String>,
    #[serde(default)]
    pub stages: Option<Vec<TouchstoneStageSpecV1>>,
    #[serde(default = "default_reference_impedance")]
    pub reference_impedance: f64,
    #[serde(default = "default_source_impedance")]
    pub source_impedance: f64,
    #[serde(default)]
    pub source_capacitance_f: f64,
    #[serde(default = "default_load_impedance")]
    pub load_impedance: f64,
    #[serde(default)]
    pub load_capacitance_f: f64,
    #[serde(default)]
    pub apply_raised_cosine_window: bool,
    #[serde(default)]
    pub frequency_step_hz: Option<f64>,
    #[serde(default)]
    pub frequency_max_hz: Option<f64>,
    #[serde(default)]
    pub impulse_length: Option<f64>,
    #[serde(default)]
    pub aggressors: Option<Vec<crate::AggressorConfigV1>>,
}

fn default_reference_impedance() -> f64 {
    50.0
}
fn default_source_impedance() -> f64 {
    50.0
}
fn default_load_impedance() -> f64 {
    50.0
}

/// Canonical name for the default Touchstone 4-port column order.
const PORT_MAP_STANDARD: &str = "tx_plus_rx_plus_tx_minus_rx_minus";
/// Canonical name for the adjacent differential-pair column order.
const PORT_MAP_ADJACENT: &str = "tx_plus_tx_minus_rx_plus_rx_minus";

fn port_map_accepts() -> String {
    format!(
        "{PORT_MAP_STANDARD} (aliases: standard, default), \
         {PORT_MAP_ADJACENT} (alias: adjacent), \
         custom:P1,P2,P3,P4 with 1-based Touchstone port numbers (for example custom:1,3,2,4)"
    )
}

fn port_map_name(port_map: PortMapV1) -> String {
    match port_map {
        PortMapV1::TxPlusRxPlusTxMinusRxMinus => PORT_MAP_STANDARD.to_owned(),
        PortMapV1::TxPlusTxMinusRxPlusRxMinus => PORT_MAP_ADJACENT.to_owned(),
        PortMapV1::Custom(indices) => format!(
            "custom:{},{},{},{}",
            indices[0] + 1,
            indices[1] + 1,
            indices[2] + 1,
            indices[3] + 1
        ),
    }
}

/// Parse the requested port map without a silent fallback.
///
/// An unknown or misspelled value is an input error that lists the accepted
/// values: falling back to the default map would silently swap TX/RX polarity
/// and produce plausible-looking but wrong differential results.
fn parse_port_map(value: Option<&str>) -> Result<PortMapV1, DirectRunError> {
    let Some(value) = value else {
        return Ok(PortMapV1::TxPlusRxPlusTxMinusRxMinus);
    };
    match value.trim() {
        "standard" | "default" | PORT_MAP_STANDARD => Ok(PortMapV1::TxPlusRxPlusTxMinusRxMinus),
        "adjacent" | PORT_MAP_ADJACENT => Ok(PortMapV1::TxPlusTxMinusRxPlusRxMinus),
        custom if custom.starts_with("custom:") => {
            let fields = custom["custom:".len()..].split(',').collect::<Vec<_>>();
            let mut indices = [0_usize; 4];
            if fields.len() != 4 {
                return Err(invalid(format!(
                    "portMap '{value}' must list four ports; accepted values: {}",
                    port_map_accepts()
                )));
            }
            for (slot, field) in indices.iter_mut().zip(&fields) {
                let port = field.trim().parse::<usize>().map_err(|_| {
                    invalid(format!(
                        "portMap '{value}' is not four 1-based port numbers; accepted values: {}",
                        port_map_accepts()
                    ))
                })?;
                if !(1..=4).contains(&port) {
                    return Err(invalid(format!(
                        "portMap '{value}' uses port {port}; Touchstone ports are 1..=4"
                    )));
                }
                *slot = port - 1;
            }
            let mut seen = [false; 4];
            for &index in &indices {
                if std::mem::replace(&mut seen[index], true) {
                    return Err(invalid(format!(
                        "portMap '{value}' repeats a port; each of 1..=4 must appear once"
                    )));
                }
            }
            Ok(PortMapV1::Custom(indices))
        }
        _ => Err(invalid(format!(
            "unknown portMap '{value}'; accepted values: {}",
            port_map_accepts()
        ))),
    }
}

fn read_stage_content(
    stage: &TouchstoneStageSpecV1,
    base_dir: &Path,
) -> Result<String, DirectRunError> {
    if let Some(text) = &stage.file_content {
        Ok(text.clone())
    } else if let Some(file_path) = &stage.file_path {
        let full_path = if Path::new(file_path).is_absolute() {
            PathBuf::from(file_path)
        } else {
            base_dir.join(file_path)
        };
        fs::read_to_string(&full_path).map_err(|e| {
            invalid(format!(
                "cannot read Touchstone file '{}': {e}",
                full_path.display()
            ))
        })
    } else {
        Err(invalid(format!(
            "stage '{}' requires either filePath or fileContent",
            stage.name
        )))
    }
}

/// Parse a Touchstone stage at its own measured frequency points.
fn load_touchstone_stage(
    stage: &TouchstoneStageSpecV1,
    base_dir: &Path,
) -> Result<(TwoPortSpectrumV1, String), DirectRunError> {
    let content = read_stage_content(stage, base_dir)?;
    let port_map = parse_port_map(stage.port_map.as_deref())?;
    let effective_map = port_map_name(port_map);

    // Detect if 2-port or 4-port by file path extension or parsing
    let is_s4p = stage
        .file_path
        .as_deref()
        .is_some_and(|p| p.to_ascii_lowercase().ends_with(".s4p"));

    let net = if is_s4p {
        let (file_ref_z, freqs, s4p_samples) = parse_touchstone_4port(&content).map_err(|e| {
            invalid(format!(
                "stage '{}' ({}) is not a usable S4P frequency grid: {e:?}; a channel needs at \
                 least two measured frequency points, so a single-point export cannot define a \
                 grid",
                stage.name,
                stage.file_path.as_deref().unwrap_or("<inline content>")
            ))
        })?;
        let mut two_port_samples = Vec::with_capacity(s4p_samples.len());
        for s4p in s4p_samples {
            let sdd = four_port_to_differential_two_port(s4p, port_map)
                .map_err(|e| invalid(format!("port mapping failed: {e:?}")))?;
            two_port_samples.push(sdd);
        }
        TwoPortSpectrumV1::try_new(&stage.name, file_ref_z, freqs, two_port_samples).map_err(
            |e| {
                invalid(format!(
                    "stage '{}' cannot be used as a frequency grid: {e}",
                    stage.name
                ))
            },
        )?
    } else {
        // Default to 2-port
        parse_touchstone_2port(&content, &stage.name).map_err(|e| {
            invalid(format!(
                "stage '{}' ({}) is not a usable S2P frequency grid: {e:?}; a channel needs at \
                 least two measured frequency points",
                stage.name,
                stage.file_path.as_deref().unwrap_or("<inline content>")
            ))
        })?
    };
    Ok((net, effective_map))
}

/// Build an analytic (formula-defined) stage directly on the simulation grid.
fn build_analytic_stage(
    stage: &TouchstoneStageSpecV1,
    ref_z: SipiOhms,
    simulation_grid: &[SipiHertz],
) -> Result<TwoPortSpectrumV1, DirectRunError> {
    let network = build_analytic_network(stage, ref_z, simulation_grid)?;
    // Analytic builders name the network after the formula; the caller names it
    // after the stage, which is what the cascade-node artifacts key on.
    if network.name() == stage.name {
        return Ok(network);
    }
    TwoPortSpectrumV1::try_new(
        &stage.name,
        network.reference_impedance(),
        network.frequencies().to_vec(),
        network.samples().to_vec(),
    )
    .map_err(|e| invalid(format!("naming stage '{}' failed: {e}", stage.name)))
}

fn build_analytic_network(
    stage: &TouchstoneStageSpecV1,
    ref_z: SipiOhms,
    simulation_grid: &[SipiHertz],
) -> Result<TwoPortSpectrumV1, DirectRunError> {
    let kind = stage.kind.as_deref().unwrap_or("touchstone_file");
    match kind {
        "analytic_thru" => create_analytic_thru_network(simulation_grid, ref_z)
            .map_err(|e| invalid(format!("thru generation failed: {e}"))),
        "analytic_delay" => {
            let delay = stage
                .delay_seconds
                .ok_or_else(|| invalid("analytic_delay stage requires delaySeconds"))?;
            create_analytic_delay_network(simulation_grid, ref_z, delay)
                .map_err(|e| invalid(format!("delay generation failed: {e}")))
        }
        "analytic_mismatched_line" => {
            let zc = stage.line_impedance_ohms.ok_or_else(|| {
                invalid("analytic_mismatched_line stage requires lineImpedanceOhms")
            })?;
            let v = stage.propagation_velocity_m_per_s.ok_or_else(|| {
                invalid("analytic_mismatched_line stage requires propagationVelocityMPerS")
            })?;
            let length = stage
                .length_m
                .ok_or_else(|| invalid("analytic_mismatched_line stage requires lengthM"))?;
            create_analytic_mismatched_line_network(simulation_grid, ref_z, zc, v, length)
                .map_err(|e| invalid(format!("mismatched line generation failed: {e}")))
        }
        unknown => Err(invalid(format!("unknown stage kind: {unknown}"))),
    }
}

fn is_file_stage(stage: &TouchstoneStageSpecV1) -> bool {
    matches!(
        stage.kind.as_deref().unwrap_or("touchstone_file"),
        "touchstone_file" | "touchstone"
    )
}

/// How one simulation-grid point was produced. The three variants partition
/// the grid exactly: every point is one of them and only one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GridClassV1 {
    /// The grid point coincides bit-for-bit with a measured sample.
    Exact,
    /// The grid point lies inside the measured band and was interpolated.
    Interpolated,
    /// The grid point lies below the measured band and was extrapolated from
    /// the de-delayed DC model (or held from the lowest measured sample when
    /// no model could be fitted).
    Extrapolated,
}

/// How a stage's f = 0 bin was obtained, for the `meta.json` DC record.
struct StageDcSynthesisV1 {
    synthesized: bool,
    source_frequency_hz: f64,
    /// S11, S12, S21, S22 — in that order: how the magnitude and phase were
    /// obtained.
    parameters: [sipi_channel::DcMagnitudeExtrapolationV1; 4],
    /// The complex value actually written into the f = 0 bin.
    values: [sipi_types::Complex64; 4],
}

/// De-delayed linear model of one file stage, used both for the f = 0 bin and
/// for the grid points between 0 Hz and the measured band.
struct StageDcModelV1 {
    models: [sipi_channel::DcLinearModelV1; 4],
}

impl StageDcModelV1 {
    fn value_at(&self, frequency_hz: f64) -> sipi_channel::TwoPortS {
        let evaluate = |model: sipi_channel::DcLinearModelV1| {
            let magnitude = model.magnitude_at(frequency_hz).max(0.0);
            let phase = model.phase_deg_at(frequency_hz).to_radians();
            sipi_types::Complex64::try_new(magnitude * phase.cos(), magnitude * phase.sin())
                .expect("de-delayed model of finite measurements stays finite")
        };
        sipi_channel::TwoPortS {
            s11: evaluate(self.models[0]),
            s12: evaluate(self.models[1]),
            s21: evaluate(self.models[2]),
            s22: evaluate(self.models[3]),
        }
    }
}

/// Complex series of the four S parameters, in S11/S12/S21/S22 order.
///
/// `sipi_channel`'s DC fit takes `rustfft` complexes, so the typed values are
/// converted once here instead of inside every fit call.
fn parameter_series(
    samples: &[sipi_channel::TwoPortS],
) -> [Vec<rustfft::num_complex::Complex<f64>>; 4] {
    let column = |get: fn(&sipi_channel::TwoPortS) -> sipi_types::Complex64| {
        samples
            .iter()
            .map(|sample| {
                let value = get(sample);
                rustfft::num_complex::Complex::new(value.real(), value.imaginary())
            })
            .collect::<Vec<_>>()
    };
    [
        column(|s| s.s11),
        column(|s| s.s12),
        column(|s| s.s21),
        column(|s| s.s22),
    ]
}

/// Build the f = 0 sample of a measured stage when the sweep starts above DC.
///
/// The DC limit of a passive network is real, but "real" does not mean "the
/// real part of the lowest measured sample": that sample is a phase-rotated
/// phasor, and past 90 deg of rotation its real part has crossed zero. Taking
/// the sign from it — the previous rule — flips the whole DC gain: on the real
/// 0.25 m ADS channel truncated to 0.25 GHz, `S21 = 0.966 @ -100 deg` gave
/// `sum(channel_impulse) = -0.969` where the measured DC gain is `+0.968`.
///
/// The fit removes the linear delay ramp `phi(f) = phi_0 - 360*tau*f` first, so
/// `phi_0` is a property of the network rather than of where the sweep started.
/// A lossless line has `phi_0 = 0` and lands on `+1`; a reflection lands on the
/// side its DC value actually has. Only the real part is written into the bin
/// because a DC bin must be real for Hermitian symmetry; the fitted `phi_0`
/// that produced it is reported in the record.
fn synthesize_dc_sample(
    stage_name: &str,
    measured: &[SipiHertz],
    samples: &[sipi_channel::TwoPortS],
) -> Result<
    (
        sipi_channel::TwoPortS,
        [sipi_channel::DcMagnitudeExtrapolationV1; 4],
        [sipi_types::Complex64; 4],
        StageDcModelV1,
    ),
    DcSynthesisRefusalV1,
> {
    let series = parameter_series(samples);
    let mut models = [sipi_channel::DcLinearModelV1 {
        magnitude_intercept: 0.0,
        magnitude_slope_per_hz: 0.0,
        phase_intercept_deg: 0.0,
        group_delay_s: 0.0,
        magnitude_points: 0,
        phase_points: 0,
        aliased_steps: 0,
        largest_phase_step_deg: 0.0,
    }; 4];
    let mut records = [sipi_channel::DcMagnitudeExtrapolationV1 {
        method: sipi_channel::DcSynthesisMethodV1::Measured,
        points_used: 0,
        value: 0.0,
        phase_fit_deg: 0.0,
        group_delay_s: 0.0,
        points_used_phase: 0,
        aliased_steps: 0,
        largest_phase_step_deg: 0.0,
    }; 4];
    let measured_step_hz = if measured.len() >= 2 {
        measured[1].get() - measured[0].get()
    } else {
        0.0
    };
    for (index, (slot, values)) in records.iter_mut().zip(series.iter()).enumerate() {
        let refusal = |cause: String| DcSynthesisRefusalV1 {
            stage_name: stage_name.to_owned(),
            parameter: DC_PARAMETER_NAMES[index],
            source_frequency_hz: measured[0].get(),
            measured_step_hz,
            measured_rows: measured.len(),
            cause,
        };
        models[index] =
            sipi_channel::fit_dc_linear_model_for_role(measured, values, DC_PARAMETER_ROLES[index])
                .map_err(|e| refusal(format!("DC model fit failed: {e}")))?;
        let (record, _) = sipi_channel::extrapolate_spectrum_at_dc_for_role(
            measured,
            values,
            DC_PARAMETER_ROLES[index],
        )
        .map_err(|e| refusal(format!("DC extrapolation failed: {e}")))?;
        *slot = record;
    }
    // Hermitian symmetry requires a real DC bin; the imaginary residue is the
    // fitted phase intercept, which the record carries.
    let values = [0_usize, 1, 2, 3].map(|index| {
        let dc = models[index].evaluate(0.0);
        sipi_types::Complex64::try_new(dc.re, 0.0)
            .expect("de-delayed DC value of finite measurements stays finite")
    });
    let dc = sipi_channel::TwoPortS {
        s11: values[0],
        s12: values[1],
        s21: values[2],
        s22: values[3],
    };
    Ok((dc, records, values, StageDcModelV1 { models }))
}

/// Complex linear interpolation of a measured stage onto the simulation grid.
///
/// Linear interpolation in frequency is exact at measured nodes and never
/// extrapolates above the measured band. When the sweep starts above DC, every
/// grid point from 0 Hz up to the measured band edge is evaluated on the
/// de-delayed model fitted by [`synthesize_dc_sample`]; none of them holds the
/// lowest measured sample. Those points are counted separately from the
/// interpolated ones so the three counters partition the grid.
/// The residual is estimated against a Catmull-Rom cubic through the same
/// measured points, which reports how much the resampling actually smooths.
fn resample_stage_network(
    net: &TwoPortSpectrumV1,
    stage_name: &str,
    simulation_grid: &[SipiHertz],
) -> Result<
    (TwoPortSpectrumV1, Value, Option<StageDcSynthesisV1>),
    StageResampleErrorV1,
> {
    let measured = net.frequencies();
    let samples = net.samples();
    let first_measured = measured[0].get();
    let last_measured = measured[measured.len() - 1].get();
    let grid_max = simulation_grid[simulation_grid.len() - 1].get();
    let grid_step = if simulation_grid.len() > 1 {
        simulation_grid[1].get() - simulation_grid[0].get()
    } else {
        0.0
    };
    let tolerance = 1e-9 * last_measured.max(1.0);
    if grid_max > last_measured + tolerance {
        return Err(StageResampleErrorV1::Other(invalid(format!(
            "stage '{stage_name}' measures up to {last_measured} Hz but the simulation grid requests {grid_max} Hz; \
             set frequencyMaxHz at or below the measured band instead of extrapolating beyond the data"
        ))));
    }

    // Below the measured band nothing can be interpolated: f = 0 and the grid
    // points between 0 and f_min are both extrapolations of the de-delayed
    // model. Holding the lowest measured sample there is not "the closest data
    // point" on an electrically long channel — it is a different phasor. On the
    // real 0.25 m ADS channel, S21(1 GHz) = 0.956 @ -40 deg while the true
    // S21(0.5 GHz) = 0.963 @ +160 deg, and the hold pushed rx peak-to-peak up by
    // 28 %.
    let dc_model = if first_measured > 0.0 {
        let (sample, records, values, model) = synthesize_dc_sample(stage_name, measured, samples)
            .map_err(StageResampleErrorV1::DcRefused)?;
        Some((sample, records, values, model))
    } else {
        None
    };
    let grid_starts_at_dc = simulation_grid[0].get() == 0.0;
    let (dc_sample, dc_records, dc_values) = match (&dc_model, grid_starts_at_dc) {
        (Some((sample, records, values, _)), true) => (Some(*sample), Some(*records), Some(*values)),
        _ => (None, None, None),
    };
    let below_band_model = dc_model.as_ref().map(|(_, _, _, model)| model);

    let interpolate = |frequency: f64| -> (sipi_channel::TwoPortS, GridClassV1) {
        if frequency <= first_measured {
            if frequency.to_bits() == first_measured.to_bits() {
                // The measured band edge, or a measured f = 0 row: exact.
                return (samples[0], GridClassV1::Exact);
            }
            if let Some(model) = below_band_model {
                return (model.value_at(frequency), GridClassV1::Extrapolated);
            }
            // No measured DC and no model (the grid starts at the band edge):
            // the lowest measured sample is all the data supports.
            return (samples[0], GridClassV1::Extrapolated);
        }
        let last_index = measured.len() - 1;
        if frequency >= last_measured {
            return (samples[last_index], GridClassV1::Exact);
        }
        let upper = measured.partition_point(|point| point.get() <= frequency);
        let lower = upper - 1;
        if measured[lower].get().to_bits() == frequency.to_bits() {
            return (samples[lower], GridClassV1::Exact);
        }
        let f0 = measured[lower].get();
        let f1 = measured[upper].get();
        let t = (frequency - f0) / (f1 - f0);
        let lerp = |a: sipi_types::Complex64, b: sipi_types::Complex64| {
            interpolate_complex(a, b, t)
        };
        let value = sipi_channel::TwoPortS {
            s11: lerp(samples[lower].s11, samples[upper].s11),
            s12: lerp(samples[lower].s12, samples[upper].s12),
            s21: lerp(samples[lower].s21, samples[upper].s21),
            s22: lerp(samples[lower].s22, samples[upper].s22),
        };
        (value, GridClassV1::Interpolated)
    };

    // Catmull-Rom cubic over the measured nodes, only for the error estimate.
    let cubic = |frequency: f64| -> Option<sipi_channel::TwoPortS> {
        if measured.len() < 3 || frequency <= first_measured || frequency >= last_measured {
            return None;
        }
        let upper = measured.partition_point(|point| point.get() <= frequency);
        let lower = upper - 1;
        let f0 = measured[lower].get();
        let f1 = measured[upper].get();
        let t = (frequency - f0) / (f1 - f0);
        let p1 = samples[lower];
        let p2 = samples[upper];
        let p0 = if lower == 0 { p1 } else { samples[lower - 1] };
        let p3 = if upper + 1 >= measured.len() {
            p2
        } else {
            samples[upper + 1]
        };
        // Component-wise Catmull-Rom.
        let component = |v0: f64, v1: f64, v2: f64, v3: f64| {
            0.5 * ((2.0 * v1)
                + (-v0 + v2) * t
                + (2.0 * v0 - 5.0 * v1 + 4.0 * v2 - v3) * t * t
                + (-v0 + 3.0 * v1 - 3.0 * v2 + v3) * t * t * t)
        };
        let pair = |a0: sipi_types::Complex64,
                    a1: sipi_types::Complex64,
                    a2: sipi_types::Complex64,
                    a3: sipi_types::Complex64| {
            sipi_types::Complex64::try_new(
                component(a0.real(), a1.real(), a2.real(), a3.real()),
                component(a0.imaginary(), a1.imaginary(), a2.imaginary(), a3.imaginary()),
            )
            .ok()
        };
        Some(sipi_channel::TwoPortS {
            s11: pair(p0.s11, p1.s11, p2.s11, p3.s11)?,
            s12: pair(p0.s12, p1.s12, p2.s12, p3.s12)?,
            s21: pair(p0.s21, p1.s21, p2.s21, p3.s21)?,
            s22: pair(p0.s22, p1.s22, p2.s22, p3.s22)?,
        })
    };

    let mut resampled = Vec::with_capacity(simulation_grid.len());
    let mut exact_points = 0_usize;
    let mut interpolated_points = 0_usize;
    let mut extrapolated_below_band_points = 0_usize;
    let mut max_error = 0.0_f64;
    let mut error_measured = false;
    for &frequency in simulation_grid {
        let f = frequency.get();
        let (value, class) = interpolate(f);
        match class {
            GridClassV1::Exact => exact_points += 1,
            GridClassV1::Interpolated => interpolated_points += 1,
            GridClassV1::Extrapolated => extrapolated_below_band_points += 1,
        }
        if let Some(reference) = cubic(f) {
            let delta = (value.s21.real() - reference.s21.real())
                .abs()
                .max((value.s21.imaginary() - reference.s21.imaginary()).abs())
                .max((value.s11.real() - reference.s11.real()).abs())
                .max((value.s11.imaginary() - reference.s11.imaginary()).abs())
                .max((value.s12.real() - reference.s12.real()).abs())
                .max((value.s12.imaginary() - reference.s12.imaginary()).abs())
                .max((value.s22.real() - reference.s22.real()).abs())
                .max((value.s22.imaginary() - reference.s22.imaginary()).abs());
            max_error = max_error.max(delta);
            error_measured = true;
        }
        resampled.push(value);
    }

    let mut max_gap = 0.0_f64;
    for window in measured.windows(2) {
        max_gap = max_gap.max(window[1].get() - window[0].get());
    }
    // Linear interpolation walks the chord between two measured samples. On an
    // electrically long channel the phasor rotates between them and the chord
    // is shorter than the arc: the interpolated |S21| is attenuated by
    // cos(dphi/2), which a magnitude-based residual cannot see because the
    // Catmull-Rom reference follows the same rotating chord. Track the largest
    // rotation per measured segment so the deficit is visible in meta.json
    // instead of hiding behind max_abs_error_estimate.
    let mut max_phase_step_deg = 0.0_f64;
    let mut worst_phase_frequency_hz = 0.0_f64;
    for (index, window) in measured.windows(2).enumerate() {
        let (a, b) = (&samples[index], &samples[index + 1]);
        let (ax, ay) = (a.s21.real(), a.s21.imaginary());
        let (bx, by) = (b.s21.real(), b.s21.imaginary());
        let cross = ax * by - ay * bx;
        let dot = ax * bx + ay * by;
        // A 180 deg reversal has dot < 0 and cross == 0; it is still a rotation.
        if dot > 0.0 || cross != 0.0 {
            let step = cross.atan2(dot).abs().to_degrees();
            if step > max_phase_step_deg {
                max_phase_step_deg = step;
                worst_phase_frequency_hz = window[0].get();
            }
        }
    }
    // A rotating phasor interpolated along a chord loses |1 - cos(dphi/2)| of
    // its magnitude. Above roughly 10 deg per measured step that is >0.4 % of
    // |S21|, which is the same order as the eye-height agreement this channel
    // path is held to, so it must not stay buried in a residual estimate.
    let chord_attenuation_db = if max_phase_step_deg > 0.0 {
        let half = (max_phase_step_deg.to_radians() / 2.0).cos();
        if half > 0.0 {
            20.0 * half.log10()
        } else {
            f64::NEG_INFINITY
        }
    } else {
        0.0
    };
    let phase_step_warning = if max_phase_step_deg > MAX_PHASE_STEP_DEG {
        Some(format!(
            "measured S21 rotates {max_phase_step_deg:.1} deg between adjacent points at {:.4e} Hz; \
             complex linear interpolation along that chord attenuates |S21| by {:.3} dB \
             (cos of half the step), which max_abs_error_estimate cannot see. \
             Supply a denser sweep or a shorter electrical length if that matters.",
            worst_phase_frequency_hz, -chord_attenuation_db
        ))
    } else {
        None
    };
    // Phase aliasing is a different failure from chord attenuation and a worse
    // one. `max_phase_step_deg` above is the principal value of the rotation,
    // so it saturates just below 180 deg and can never reveal an alias: the
    // real 0.5 GHz decimation of the ADS channel rotates -200 deg per point and
    // reports 160. The only record of the alias is the DC fit's counter, which
    // knows how many steps had to be folded down a full turn to stay causal.
    // Every accepted aliased sweep must say out loud that its delay — and with
    // it the sign of the synthesized DC gain — was decoded, not measured.
    let aliased_phase_steps = below_band_model
        .map(|model| {
            model
                .models
                .iter()
                .map(|model| model.aliased_steps)
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    let phase_alias_warning = if aliased_phase_steps > 0 {
        Some(format!(
            "{aliased_phase_steps} phase step(s) of the DC fit exceed 180 deg and were decoded onto \
             the causal branch: the folded rotation reports {max_phase_step_deg:.1} deg, so the \
             measurement itself cannot say whether the step was -200 deg or +160 deg. The \
             unwrapped group delay and the sign of the synthesized DC gain rest on the assumption \
             that the network is passive. A sweep dense enough to keep every step below 180 deg \
             would remove the ambiguity; where the causal branch produces an impossible fit the \
             run is refused instead (see dc_magnitude_extrapolation)."
        ))
    } else {
        None
    };
    // The three counters must partition the grid: a point is measured exactly,
    // interpolated inside the measured band, or extrapolated below it. The
    // previous code counted the synthesized f = 0 bin as "interpolated" on top
    // of the real interpolation, so the three summed to simulation_points + 1.
    debug_assert_eq!(
        exact_points + interpolated_points + extrapolated_below_band_points,
        simulation_grid.len()
    );
    let below_band_warning = if extrapolated_below_band_points > 0 {
        Some(format!(
            "{extrapolated_below_band_points} grid point(s) below the measured band edge \
             {first_measured:.4e} Hz were extrapolated from the de-delayed DC model, not \
             held. A zero-order hold there drops a different phasor into the grid: on the \
             real 0.25 m ADS channel the 0.5 GHz hold point (S21(1 GHz) = 0.956 @ -40 deg \
             standing in for S21(0.5 GHz) = 0.963 @ +160 deg) moved rx peak-to-peak by \
             28 to 36 % depending on the pattern. Treat these points as extrapolation, \
             not measurement."
        ))
    } else {
        None
    };
    let diagnostic = json!({
        "method": "linear_complex_in_frequency",
        "measured_points": measured.len(),
        "measured_min_hz": first_measured,
        "measured_max_hz": last_measured,
        "simulation_points": simulation_grid.len(),
        "exact_points": exact_points,
        "interpolated_points": interpolated_points,
        "held_below_band_points": extrapolated_below_band_points,
        "below_band_points": extrapolated_below_band_points,
        "grid_partition_rule": "exact_points + interpolated_points + held_below_band_points == simulation_points",
        "held_below_band_rule": if below_band_model.is_some() {
            "below the measured band the de-delayed DC model |S(f)| exp(j(phi_0 - 360*tau*f)) is evaluated, not the lowest measured sample"
        } else {
            "lowest measured sample is held below the measured band (no de-delayed model could be fitted)"
        },
        "held_below_band_warning": below_band_warning,
        "max_measured_gap_hz": max_gap,
        "max_measured_gap_bins": if grid_step > 0.0 { Some(max_gap / grid_step) } else { None },
        "max_phase_step_deg": max_phase_step_deg,
        "max_phase_step_frequency_hz": worst_phase_frequency_hz,
        "max_phase_step_threshold_deg": MAX_PHASE_STEP_DEG,
        "chord_attenuation_estimate_db": -chord_attenuation_db,
        "chord_attenuation_warning": phase_step_warning,
        "phase_alias_threshold_deg": 180.0,
        "phase_alias_warning": phase_alias_warning,
        "max_abs_error_estimate": if error_measured { Some(max_error) } else { None },
        "error_estimate_method": "max |linear - catmull_rom| over grid points",
        "max_abs_error_estimate_scope": "linear-vs-cubic through the same measured nodes; \
            a cubic follows the same rotating chord, so this does NOT bound the \
            chord-vs-arc magnitude deficit — compare max_phase_step_deg for that",
        "dc_bin_synthesized": dc_sample.is_some(),
        "dc_bin_rule": if dc_sample.is_some() {
            "linear delay ramp phi_0 - 360*tau*f fitted on the lowest measured points and removed; |S(0)| extrapolated linearly; the real part of |S(0)| exp(j*phi_0) written into the bin"
        } else {
            "measured f = 0 sample used as-is"
        },
    });
    let network = TwoPortSpectrumV1::try_new(
        stage_name,
        net.reference_impedance(),
        simulation_grid.to_vec(),
        resampled,
    )
    .map_err(|e| StageResampleErrorV1::Other(invalid(format!("resampling stage '{stage_name}' failed: {e}"))))?;
    let dc_record = match (dc_records, dc_values) {
        (Some(parameters), Some(values)) => StageDcSynthesisV1 {
            synthesized: true,
            source_frequency_hz: first_measured,
            parameters,
            values,
        },
        _ => {
            // The file carries a measured f = 0 row; report the values as they
            // stand so the record is complete for both cases. When the sweep
            // starts above DC but the simulation grid does not reach 0 Hz, the
            // de-delayed fit is still what the grid points below the band use,
            // so its parameters are the honest record even though no f = 0 bin
            // was written.
            match dc_model {
                Some((_, parameters, values, _)) => StageDcSynthesisV1 {
                    synthesized: false,
                    source_frequency_hz: first_measured,
                    parameters,
                    values,
                },
                None => {
                    let as_measured = |value: sipi_types::Complex64| {
                        sipi_channel::DcMagnitudeExtrapolationV1 {
                            method: sipi_channel::DcSynthesisMethodV1::Measured,
                            points_used: 0,
                            value: value.real().hypot(value.imaginary()),
                            phase_fit_deg: value.imaginary().atan2(value.real()).to_degrees(),
                            group_delay_s: 0.0,
                            points_used_phase: 0,
                            aliased_steps: 0,
                            largest_phase_step_deg: 0.0,
                        }
                    };
                    StageDcSynthesisV1 {
                        synthesized: false,
                        source_frequency_hz: 0.0,
                        parameters: [
                            as_measured(samples[0].s11),
                            as_measured(samples[0].s12),
                            as_measured(samples[0].s21),
                            as_measured(samples[0].s22),
                        ],
                        values: [samples[0].s11, samples[0].s12, samples[0].s21, samples[0].s22],
                    }
                }
            }
        }
    };
    Ok((network, diagnostic, Some(dc_record)))
}

fn dc_parameter_json(
    record: sipi_channel::DcMagnitudeExtrapolationV1,
    value: sipi_types::Complex64,
) -> Value {
    json!({
        "method": record.method.as_str(),
        "points_used": record.points_used,
        "magnitude": record.value,
        "value_re": value.real(),
        "value_im": value.imaginary(),
        "phase_fit_deg": record.phase_fit_deg,
        "group_delay_s": record.group_delay_s,
        "points_used_phase": record.points_used_phase,
        // Non-zero `aliased_steps` means the measured step exceeded 180 deg and
        // only the causality assumption decided which way the phase went. The
        // fit above is accepted only when it stayed inside the physical
        // envelope; these two fields say how close to the edge it was.
        "aliased_steps": record.aliased_steps,
        "largest_phase_step_deg": record.largest_phase_step_deg,
    })
}

/// One stage of the assembled cascade plus its `meta.json` diagnostics.
struct AssembledStageV1 {
    network: TwoPortSpectrumV1,
    diagnostic: Value,
}

/// Whether the assembled grid's DC bin rests on measured data.
///
/// The simulation grid always starts at 0 Hz so the FFT lattice is fixed, but
/// a real HFSS export usually starts at 1 GHz. In that case the 0 Hz sample is
/// the lowest measured point, which is a synthesis, not a measurement, and
/// `meta.json` must say so.
struct DcCoverageV1 {
    measured: bool,
    source_frequency_hz: f64,
    /// Per file stage, how each S parameter's f = 0 bin was obtained. Empty
    /// entries are analytic stages, which are evaluated at 0 Hz exactly.
    stage_records: Vec<Option<StageDcSynthesisV1>>,
}

/// Build every stage on one common frequency grid.
///
/// File stages are resampled explicitly onto the grid (never placed by array
/// index), and the grid is truncated to the narrowest measured band so no
/// stage is extrapolated beyond its data.
fn assemble_stages(
    specs: &[TouchstoneStageSpecV1],
    base_dir: &Path,
    ref_z: SipiOhms,
    df: f64,
    requested_last_bin: usize,
) -> Result<(Vec<SipiHertz>, Vec<AssembledStageV1>, DcCoverageV1), StageResampleErrorV1> {
    let mut loaded: Vec<Option<(TwoPortSpectrumV1, String)>> = Vec::with_capacity(specs.len());
    for spec in specs {
        loaded.push(if is_file_stage(spec) {
            Some(load_touchstone_stage(spec, base_dir).map_err(StageResampleErrorV1::Other)?)
        } else {
            None
        });
    }

    // Truncate the requested band to the narrowest measured file band.
    let mut effective_max_hz = requested_last_bin as f64 * df;
    let mut measured_min_hz: Option<f64> = None;
    for entry in loaded.iter().flatten() {
        let net = &entry.0;
        effective_max_hz =
            effective_max_hz.min(net.frequencies()[net.frequencies().len() - 1].get());
        let first = net.frequencies()[0].get();
        measured_min_hz = Some(measured_min_hz.map_or(first, |current: f64| current.max(first)));
    }
    // A grid point below every measured file band has no measured DC: its
    // magnitude is extrapolated to f = 0, which is a synthesis and must be
    // reported as such.
    let mut last_bin = if df > 0.0 {
        (effective_max_hz / df + 1e-9).floor() as usize
    } else {
        requested_last_bin
    };
    last_bin = last_bin.min(requested_last_bin);
    if last_bin == 0 {
        return Err(StageResampleErrorV1::Other(invalid(
            "the measured Touchstone band is narrower than one frequency step; lower frequencyStepHz or supply a wider sweep",
        )));
    }
    let simulation_grid = (0..=last_bin)
        .map(|i| SipiHertz::try_new(i as f64 * df).expect("finite grid point"))
        .collect::<Vec<_>>();

    let mut stages = Vec::with_capacity(specs.len());
    let mut stage_records = Vec::with_capacity(specs.len());
    for (spec, entry) in specs.iter().zip(loaded) {
        match entry {
            Some((net, effective_map)) => {
                let (network, resampling, dc_record) =
                    resample_stage_network(&net, &spec.name, &simulation_grid)?;
                stage_records.push(dc_record);
                stages.push(AssembledStageV1 {
                    diagnostic: json!({
                        "name": spec.name,
                        "kind": "touchstone",
                        "source": spec.file_path.clone().or_else(|| Some("<inline content>".into())),
                        "port_map": {
                            "requested": spec.port_map.clone(),
                            "effective": effective_map,
                            "indices_1_based": {
                                "tx_plus": net_port_map_indices(&effective_map)[0],
                                "tx_minus": net_port_map_indices(&effective_map)[1],
                                "rx_plus": net_port_map_indices(&effective_map)[2],
                                "rx_minus": net_port_map_indices(&effective_map)[3],
                            },
                        },
                        "resampling": resampling,
                        "sampleCount": network.sample_count(),
                        "referenceImpedance": network.reference_impedance().get(),
                    }),
                    network,
                });
            }
            None => {
                let network = build_analytic_stage(spec, ref_z, &simulation_grid)
                .map_err(StageResampleErrorV1::Other)?;
                stage_records.push(None);
                stages.push(AssembledStageV1 {
                    diagnostic: json!({
                        "name": spec.name,
                        "kind": spec.kind,
                        "sampleCount": network.sample_count(),
                        "referenceImpedance": network.reference_impedance().get(),
                    }),
                    network,
                });
            }
        }
    }
    let dc_coverage = match measured_min_hz {
        Some(first) if first > 0.0 => DcCoverageV1 {
            measured: false,
            source_frequency_hz: first,
            stage_records,
        },
        _ => DcCoverageV1 {
            measured: true,
            source_frequency_hz: 0.0,
            stage_records,
        },
    };
    Ok((simulation_grid, stages, dc_coverage))
}

/// Assemble stages directly on the raw measured Touchstone frequency points for
/// `--channel-policy idem-state-space-v1` with zero Cartesian resampling and
/// zero zero-order-hold DC synthesis.
fn assemble_stages_raw_for_idem(
    specs: &[TouchstoneStageSpecV1],
    base_dir: &Path,
    ref_z: SipiOhms,
    fallback_grid: &[SipiHertz],
) -> Result<(Vec<SipiHertz>, Vec<AssembledStageV1>, DcCoverageV1), DirectRunError> {
    let mut loaded: Vec<Option<(TwoPortSpectrumV1, String)>> = Vec::with_capacity(specs.len());
    for spec in specs {
        loaded.push(if is_file_stage(spec) {
            Some(load_touchstone_stage(spec, base_dir)?)
        } else {
            None
        });
    }

    let active_grid = loaded
        .iter()
        .flatten()
        .next()
        .map(|(net, _)| net.frequencies().to_vec())
        .unwrap_or_else(|| fallback_grid.to_vec());
    if active_grid.len() < 2 {
        return Err(invalid("IdEM stage assembly requires at least two frequency points"));
    }

    let mut stages = Vec::with_capacity(specs.len());
    let mut stage_records = Vec::with_capacity(specs.len());
    let mut measured_min_hz: Option<f64> = None;

    for (spec, entry) in specs.iter().zip(loaded) {
        match entry {
            Some((net, effective_map)) => {
                let first = net.frequencies()[0].get();
                let last = net.frequencies()[net.frequencies().len() - 1].get();
                measured_min_hz =
                    Some(measured_min_hz.map_or(first, |current: f64| current.max(first)));
                let network = if net.name() != spec.name {
                    TwoPortSpectrumV1::try_new(
                        &spec.name,
                        net.reference_impedance(),
                        net.frequencies().to_vec(),
                        net.samples().to_vec(),
                    )
                    .map_err(|e| invalid(format!("naming stage failed: {e}")))?
                } else {
                    net
                };
                stage_records.push(None);
                stages.push(AssembledStageV1 {
                    diagnostic: json!({
                        "name": spec.name,
                        "kind": "touchstone",
                        "source": spec.file_path.clone().or_else(|| Some("<inline content>".into())),
                        "port_map": {
                            "requested": spec.port_map.clone(),
                            "effective": effective_map,
                            "indices_1_based": {
                                "tx_plus": net_port_map_indices(&effective_map)[0],
                                "tx_minus": net_port_map_indices(&effective_map)[1],
                                "rx_plus": net_port_map_indices(&effective_map)[2],
                                "rx_minus": net_port_map_indices(&effective_map)[3],
                            },
                        },
                        "resampling": {
                            "method": "none_native_measured_grid_idem",
                            "measured_points": network.sample_count(),
                            "measured_min_hz": first,
                            "measured_max_hz": last,
                        },
                        "sampleCount": network.sample_count(),
                        "referenceImpedance": network.reference_impedance().get(),
                    }),
                    network,
                });
            }
            None => {
                let network = build_analytic_stage(spec, ref_z, &active_grid)?;
                stage_records.push(None);
                stages.push(AssembledStageV1 {
                    diagnostic: json!({
                        "name": spec.name,
                        "kind": spec.kind,
                        "sampleCount": network.sample_count(),
                        "referenceImpedance": network.reference_impedance().get(),
                    }),
                    network,
                });
            }
        }
    }

    let dc_coverage = match measured_min_hz {
        Some(first) if first > 0.0 => DcCoverageV1 {
            measured: false,
            source_frequency_hz: first,
            stage_records,
        },
        _ => DcCoverageV1 {
            measured: true,
            source_frequency_hz: 0.0,
            stage_records,
        },
    };
    Ok((active_grid, stages, dc_coverage))
}

/// 1-based Touchstone port numbers for a canonical port-map name.
fn net_port_map_indices(name: &str) -> [usize; 4] {
    if name == PORT_MAP_ADJACENT {
        [1, 2, 3, 4]
    } else if let Some(rest) = name.strip_prefix("custom:") {
        let mut indices = [1_usize; 4];
        for (slot, field) in indices.iter_mut().zip(rest.split(',')) {
            *slot = field.trim().parse::<usize>().unwrap_or(1);
        }
        indices
    } else {
        [1, 3, 2, 4]
    }
}

fn resolve_aggressor_channel(
    agg: &crate::AggressorConfigV1,
    base_dir: &Path,
    ref_z: SipiOhms,
    simulation_grid: &[SipiHertz],
) -> Result<TwoPortSpectrumV1, DirectRunError> {
    if let Some(coeff) = agg.coupling_coeff {
        let is_next = agg.kind.to_lowercase() == "next";
        let tau = agg.delay_seconds.unwrap_or(100.0e-12);
        create_analytic_coupled_crosstalk_network(simulation_grid, ref_z, coeff, tau, is_next)
            .map_err(|e| invalid(format!("analytic crosstalk channel failed: {e}")))
    } else if agg.channel_content.is_some() || agg.channel_file.is_some() {
        let stage = TouchstoneStageSpecV1 {
            name: agg.name.clone(),
            kind: None,
            file_path: agg.channel_file.clone(),
            file_content: agg.channel_content.clone(),
            port_map: None,
            delay_seconds: None,
            line_impedance_ohms: None,
            propagation_velocity_m_per_s: None,
            length_m: None,
        };
        let (net, _) = load_touchstone_stage(&stage, base_dir)?;
        let (network, _, _) = resample_stage_network(&net, &agg.name, simulation_grid)?;
        Ok(network)
    } else {
        let tau = agg.delay_seconds.unwrap_or(50.0e-12);
        create_analytic_coupled_crosstalk_network(simulation_grid, ref_z, 0.05, tau, false)
            .map_err(|e| invalid(format!("default crosstalk channel failed: {e}")))
    }
}

/// The explicit stage list, or the single top-level file/content stage.
fn stage_specs(config: &TouchstoneNetworkChannelConfigV1) -> Result<Vec<TouchstoneStageSpecV1>, DirectRunError> {
    if let Some(stage_list) = &config.stages {
        if stage_list.is_empty() {
            return Err(invalid("stages list must not be empty"));
        }
        Ok(stage_list.clone())
    } else if config.file_path.is_some() || config.file_content.is_some() {
        Ok(vec![TouchstoneStageSpecV1 {
            name: "primary_touchstone".into(),
            kind: Some("touchstone_file".into()),
            file_path: config.file_path.clone(),
            file_content: config.file_content.clone(),
            port_map: config.port_map.clone(),
            delay_seconds: None,
            line_impedance_ohms: None,
            propagation_velocity_m_per_s: None,
            length_m: None,
        }])
    } else {
        Err(invalid(
            "must specify either 'stages', 'filePath', or 'fileContent'",
        ))
    }
}

/// Resolve a Touchstone/cascade channel specification into a discrete impulse response ChannelResponseV1.
pub fn resolve_touchstone_channel_response(
    bytes: &[u8],
    base_dir: &Path,
) -> Result<ChannelResponseV1, DirectRunError> {
    resolve_touchstone_channel_response_impl(bytes, base_dir, false)
}

/// Resolve a Touchstone/cascade channel specification via Delay-VF + FOH state-space.
pub fn resolve_idem_state_space_channel_response(
    bytes: &[u8],
    base_dir: &Path,
) -> Result<ChannelResponseV1, DirectRunError> {
    resolve_touchstone_channel_response_impl(bytes, base_dir, true)
}

fn resolve_touchstone_channel_response_impl(
    bytes: &[u8],
    base_dir: &Path,
    use_idem_state_space: bool,
) -> Result<ChannelResponseV1, DirectRunError> {
    let input: SimulationInputV1 =
        serde_json::from_slice(bytes).map_err(|error| DirectRunError::Json(error.to_string()))?;
    input.validate().map_err(NativeSimulationError::from)?;

    let raw: Value = serde_json::from_slice(bytes).map_err(|e| DirectRunError::Json(e.to_string()))?;
    let channel_val = raw.get("channel").ok_or_else(|| invalid("missing channel object"))?;
    let channel_inner = channel_val.get("value").unwrap_or(channel_val);

    let config: TouchstoneNetworkChannelConfigV1 = serde_json::from_value(channel_inner.clone())
        .map_err(|e| invalid(format!("invalid touchstone channel config: {e}")))?;

    let dt = input.timebase.sample_interval.0;
    if dt <= 0.0 {
        return Err(invalid("sample interval must be positive"));
    }

    let bits = match &input.pattern {
        PatternV1::Prbs { .. } => {
            usize::try_from(input.timebase.nbits).map_err(|_| resource_limit())?
        }
        PatternV1::ExplicitBits { bits, .. } => {
            if bits.is_empty() || bits.len() as u64 != input.timebase.nbits {
                return Err(invalid("explicit bits must match the declared timebase"));
            }
            bits.len()
        }
    };
    let encoded_bits = if input.rx.viterbi_enabled && input.rx.viterbi.as_ref().is_some_and(|v| v.fec) {
        bits.checked_mul(2).ok_or_else(resource_limit)?
    } else {
        bits
    };
    let symbols = if matches!(input.modulation, ModulationV1::Pam4) {
        encoded_bits / 2
    } else {
        encoded_bits
    };
    let sample_count = symbols
        .checked_mul(input.timebase.samples_per_ui as usize)
        .ok_or_else(resource_limit)?;

    let ref_z = SipiOhms::try_new(config.reference_impedance)
        .map_err(|_| invalid("reference impedance must be positive"))?;

    let needs_simulation_grid = !use_idem_state_space
        || config.stages.as_ref().is_some_and(|list| {
            list.iter().any(|s| {
                !matches!(
                    s.kind.as_deref().unwrap_or("touchstone_file"),
                    "touchstone_file" | "touchstone"
                )
            })
        });

    let specs = stage_specs(&config)?;
    let stage_networks = if use_idem_state_space {
        let fallback_grid = if needs_simulation_grid {
            let df = config.frequency_step_hz.unwrap_or(1.0 / (sample_count as f64 * dt));
            let n_fft_float = 1.0 / (df * dt);
            let n_fft = n_fft_float.round() as usize;
            if (n_fft_float - n_fft as f64).abs() > 1e-6 || n_fft < 2 || n_fft % 2 != 0 {
                return Err(invalid("frequency step and dt must yield an even integer FFT length"));
            }
            let last_bin = match config.frequency_max_hz {
                Some(max_f) => (max_f / df).round().min((n_fft / 2) as f64) as usize,
                None => n_fft / 2,
            };
            if last_bin == 0 {
                return Err(invalid("maximum frequency must be greater than zero"));
            }
            (0..=last_bin)
                .map(|i| SipiHertz::try_new(i as f64 * df).unwrap())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let (_grid, stages, _dc) =
            assemble_stages_raw_for_idem(&specs, base_dir, ref_z, &fallback_grid)?;
        stages.into_iter().map(|s| s.network).collect::<Vec<_>>()
    } else {
        let df = config.frequency_step_hz.unwrap_or(1.0 / (sample_count as f64 * dt));
        let n_fft_float = 1.0 / (df * dt);
        let n_fft = n_fft_float.round() as usize;
        if (n_fft_float - n_fft as f64).abs() > 1e-6 || n_fft < 2 || n_fft % 2 != 0 {
            return Err(invalid("frequency step and dt must yield an even integer FFT length"));
        }
        let last_bin = match config.frequency_max_hz {
            Some(max_f) => {
                let bin = (max_f / df).round() as usize;
                bin.min(n_fft / 2)
            }
            None => n_fft / 2,
        };
        if last_bin == 0 {
            return Err(invalid("maximum frequency must be greater than zero"));
        }
        // This entry point has no output directory, so a refused DC bin cannot be
        // recorded: it becomes an ordinary error and the caller sees no artifacts.
        let (_simulation_grid, stages, _dc_coverage) =
            assemble_stages(&specs, base_dir, ref_z, df, last_bin).map_err(DirectRunError::from)?;
        stages.into_iter().map(|stage| stage.network).collect::<Vec<_>>()
    };

    let cascaded_network = cascade_network_stages("total_cascaded_network", &stage_networks)
        .map_err(|e| invalid(format!("cascading network stages failed: {e}")))?;

    let source_term = TerminationParamsV1::new(
        SipiOhms::try_new(config.source_impedance)
            .map_err(|_| invalid("source impedance must be positive"))?,
        config.source_capacitance_f,
    )
    .map_err(|e| invalid(format!("invalid source termination: {e}")))?;

    let load_term = TerminationParamsV1::new(
        SipiOhms::try_new(config.load_impedance)
            .map_err(|_| invalid("load impedance must be positive"))?,
        config.load_capacitance_f,
    )
    .map_err(|e| invalid(format!("invalid load termination: {e}")))?;

    let loaded_transfer = calculate_loaded_voltage_transfer(&cascaded_network, source_term, load_term)
        .map_err(|e| invalid(format!("calculating loaded transfer failed: {e}")))?;

    let kernel = if use_idem_state_space {
        let power_scale = (config.load_impedance / config.source_impedance).sqrt();
        let normalized_transfer = loaded_transfer
            .iter()
            .map(|&h| h / power_scale)
            .collect::<Vec<_>>();
        let model = fit_delay_vf_scalar_v1(
            cascaded_network.frequencies(),
            &normalized_transfer,
            &DelayVfConfigV1::default(),
        )
        .map_err(|e| invalid(format!("IdEM Delay-VF fit failed: {e:?}")))?;
        let max_len = config
            .impulse_length
            .map(|l| ((l / dt).round() as usize).clamp(64, 32768))
            .unwrap_or_else(|| sample_count.clamp(2048, 32768));
        let mut k = model
            .foh_discrete_kernel(dt, max_len, 1.0e-8)
            .map_err(|e| invalid(format!("IdEM FOH kernel synthesis failed: {e:?}")))?;
        for v in &mut k {
            *v *= power_scale;
        }
        k
    } else {
        let impulse_len = config.impulse_length.map(|l| SipiSeconds::try_new(l).unwrap());
        let (k, _) = spectrum_to_discrete_kernel(
            cascaded_network.frequencies(),
            &loaded_transfer,
            SipiSeconds::try_new(dt).unwrap(),
            config.apply_raised_cosine_window,
            impulse_len,
        )
        .map_err(|e| invalid(format!("spectrum to kernel IFFT failed: {e}")))?;
        k
    };

    let impulse_v_per_s = kernel.iter().map(|&v| v / dt).collect::<Vec<_>>();

    Ok(ChannelResponseV1 {
        sample_interval: Seconds(dt),
        impulse_response_volts_per_second: impulse_v_per_s,
        source_impedance: Ohms(config.source_impedance),
        load_impedance: Ohms(config.load_impedance),
    })
}

pub fn run_channel_touchstone_network_json(
    bytes: &[u8],
    input_file: &Path,
    output_dir: &Path,
) -> Result<DirectRunReport, DirectRunError> {
    run_channel_touchstone_network_impl(bytes, input_file, output_dir, false)
}

pub fn run_channel_idem_state_space_json(
    bytes: &[u8],
    input_file: &Path,
    output_dir: &Path,
) -> Result<DirectRunReport, DirectRunError> {
    if let Ok(raw) = serde_json::from_slice::<Value>(bytes) {
        if raw
            .get("channel")
            .and_then(|ch| ch.get("kind"))
            .and_then(Value::as_str)
            == Some("metallic_line")
        {
            return crate::physical_channel::run_channel_physical_idem_json(
                bytes, input_file, output_dir,
            );
        }
    }
    run_channel_touchstone_network_impl(bytes, input_file, output_dir, true)
}

fn run_channel_touchstone_network_impl(
    bytes: &[u8],
    input_file: &Path,
    output_dir: &Path,
    use_idem_state_space: bool,
) -> Result<DirectRunReport, DirectRunError> {
    let _: SimulationInputV1 =
        serde_json::from_slice(bytes).map_err(|error| DirectRunError::Json(error.to_string()))?;
    let input = strict_simulation_input_json(bytes)?;
    input.validate().map_err(NativeSimulationError::from)?;

    let base_dir = input_file.parent().unwrap_or_else(|| Path::new("."));

    // Extract configuration from raw Value to allow flexible channel payload
    let raw: Value = serde_json::from_slice(bytes).map_err(|e| DirectRunError::Json(e.to_string()))?;
    let channel_val = raw.get("channel").ok_or_else(|| invalid("missing channel object"))?;
    let channel_inner = channel_val.get("value").unwrap_or(channel_val);

    let config: TouchstoneNetworkChannelConfigV1 = serde_json::from_value(channel_inner.clone())
        .map_err(|e| invalid(format!("invalid touchstone channel config: {e}")))?;

    let dt = input.timebase.sample_interval.0;
    if dt <= 0.0 {
        return Err(invalid("sample interval must be positive"));
    }

    let bits = match &input.pattern {
        PatternV1::Prbs { .. } => {
            usize::try_from(input.timebase.nbits).map_err(|_| resource_limit())?
        }
        PatternV1::ExplicitBits { bits, .. } => {
            if bits.is_empty() || bits.len() as u64 != input.timebase.nbits {
                return Err(invalid("explicit bits must match the declared timebase"));
            }
            bits.len()
        }
    };
    let encoded_bits = if input.rx.viterbi_enabled && input.rx.viterbi.as_ref().is_some_and(|v| v.fec) {
        bits.checked_mul(2).ok_or_else(resource_limit)?
    } else {
        bits
    };
    let symbols = if matches!(input.modulation, ModulationV1::Pam4) {
        encoded_bits / 2
    } else {
        encoded_bits
    };
    let sample_count = symbols
        .checked_mul(input.timebase.samples_per_ui as usize)
        .ok_or_else(resource_limit)?;

    let ref_z = SipiOhms::try_new(config.reference_impedance)
        .map_err(|_| invalid("reference impedance must be positive"))?;

    // Determine simulation frequency grid parameters (pure Touchstone under
    // idem-state-space-v1 operates directly on native measured frequency points
    // without FFT grid coercion or Cartesian resampling).
    let needs_simulation_grid = !use_idem_state_space
        || config.stages.as_ref().is_some_and(|list| {
            list.iter().any(|s| {
                !matches!(
                    s.kind.as_deref().unwrap_or("touchstone_file"),
                    "touchstone_file" | "touchstone"
                )
            })
        })
        || config.aggressors.as_ref().is_some_and(|list| {
            list.iter().any(|a| {
                a.coupling_coeff.is_some()
                    || (a.channel_content.is_none() && a.channel_file.is_none())
            })
        });

    let specs = stage_specs(&config)?;
    let (simulation_grid, assembled, dc_coverage) = if use_idem_state_space {
        let fallback_grid = if needs_simulation_grid {
            let df = config.frequency_step_hz.unwrap_or(1.0 / (sample_count as f64 * dt));
            let n_fft_float = 1.0 / (df * dt);
            let n_fft = n_fft_float.round() as usize;
            if (n_fft_float - n_fft as f64).abs() > 1e-6 || n_fft < 2 || n_fft % 2 != 0 {
                return Err(invalid("frequency step and dt must yield an even integer FFT length"));
            }
            let last_bin = match config.frequency_max_hz {
                Some(max_f) => (max_f / df).round().min((n_fft / 2) as f64) as usize,
                None => n_fft / 2,
            };
            if last_bin == 0 {
                return Err(invalid("maximum frequency must be greater than zero"));
            }
            (0..=last_bin)
                .map(|i| SipiHertz::try_new(i as f64 * df).unwrap())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        assemble_stages_raw_for_idem(&specs, base_dir, ref_z, &fallback_grid)?
    } else {
        let df = config.frequency_step_hz.unwrap_or(1.0 / (sample_count as f64 * dt));
        let n_fft_float = 1.0 / (df * dt);
        let n_fft = n_fft_float.round() as usize;
        if (n_fft_float - n_fft as f64).abs() > 1e-6 || n_fft < 2 || n_fft % 2 != 0 {
            return Err(invalid("frequency step and dt must yield an even integer FFT length"));
        }
        let last_bin = match config.frequency_max_hz {
            Some(max_f) => {
                let bin = (max_f / df).round() as usize;
                bin.min(n_fft / 2)
            }
            None => n_fft / 2,
        };
        if last_bin == 0 {
            return Err(invalid("maximum frequency must be greater than zero"));
        }
        // A refused DC bin is not an ordinary input error: the run must stop before
        // any waveform is produced, and `meta.json` must say what was refused. The
        // output directory exists already (the CLI claimed it before this route),
        // so the refusal record can be written there.
        match assemble_stages(&specs, base_dir, ref_z, df, last_bin) {
            Ok(assembled) => assembled,
            Err(StageResampleErrorV1::DcRefused(refusal)) => {
                return Err(refuse_dc_synthesis(output_dir, &refusal));
            }
            Err(StageResampleErrorV1::Other(error)) => return Err(error),
        }
    };
    let stage_diagnostics = assembled
        .iter()
        .map(|stage| stage.diagnostic.clone())
        .collect::<Vec<_>>();
    let stages = assembled
        .into_iter()
        .map(|stage| stage.network)
        .collect::<Vec<_>>();

    // Cascade stages
    let cascaded_network = cascade_network_stages("total_cascaded_network", &stages)
        .map_err(|e| invalid(format!("cascading network stages failed: {e}")))?;

    // Diagnostics
    let grid_diag = assess_frequency_grid_coverage(
        cascaded_network.frequencies(),
        Some(SipiSeconds::try_new(dt).unwrap()),
    )
    .map_err(|e| invalid(format!("grid assessment failed: {e}")))?;

    let passivity_diag = evaluate_sampled_passivity(&cascaded_network)
        .map_err(|e| invalid(format!("passivity assessment failed: {e}")))?;

    let reciprocity_diag = evaluate_sampled_reciprocity(&cascaded_network)
        .map_err(|e| invalid(format!("reciprocity assessment failed: {e}")))?;

    // Terminations and loaded voltage transfer
    let source_term = TerminationParamsV1::new(
        SipiOhms::try_new(config.source_impedance)
            .map_err(|_| invalid("source impedance must be positive"))?,
        config.source_capacitance_f,
    )
    .map_err(|e| invalid(format!("invalid source termination: {e}")))?;

    let load_term = TerminationParamsV1::new(
        SipiOhms::try_new(config.load_impedance)
            .map_err(|_| invalid("load impedance must be positive"))?,
        config.load_capacitance_f,
    )
    .map_err(|e| invalid(format!("invalid load termination: {e}")))?;

    let loaded_transfer = calculate_loaded_voltage_transfer(&cascaded_network, source_term, load_term)
        .map_err(|e| invalid(format!("calculating loaded transfer failed: {e}")))?;

    // Single final FD-to-TD transformation (IFFT or IdEM Delay-VF + FOH state-space)
    let impulse_len = config.impulse_length.map(|l| SipiSeconds::try_new(l).unwrap());
    let (kernel, kernel_metrics, idem_diagnostics) = if use_idem_state_space {
        let power_scale = (config.load_impedance / config.source_impedance).sqrt();
        let normalized_transfer = loaded_transfer
            .iter()
            .map(|&h| h / power_scale)
            .collect::<Vec<_>>();
        let model = fit_delay_vf_scalar_v1(
            cascaded_network.frequencies(),
            &normalized_transfer,
            &DelayVfConfigV1::default(),
        )
        .map_err(|e| invalid(format!("IdEM Delay-VF fit failed: {e:?}")))?;
        let max_len = config
            .impulse_length
            .map(|l| ((l / dt).round() as usize).clamp(64, 32768))
            .unwrap_or_else(|| sample_count.clamp(2048, 32768));
        let mut k = model
            .foh_discrete_kernel(dt, max_len, 1.0e-8)
            .map_err(|e| invalid(format!("IdEM FOH kernel synthesis failed: {e:?}")))?;
        for v in &mut k {
            *v *= power_scale;
        }

        let mut peak_index = 0_usize;
        let mut peak_value = 0.0_f64;
        let mut total_energy = 0.0_f64;
        for (idx, &v) in k.iter().enumerate() {
            total_energy += v * v;
            if v.abs() > peak_value.abs() {
                peak_value = v;
                peak_index = idx;
            }
        }
        let tail_start = (k.len() * 9) / 10;
        let tail_energy: f64 = k[tail_start..].iter().map(|v| v * v).sum();
        let dc_gain_val = model.dc_gain() * power_scale;
        let metrics = KernelMetricsV1 {
            peak_index,
            peak_time_s: peak_index as f64 * dt,
            peak_value,
            total_energy,
            tail_energy_ratio: if total_energy > 0.0 {
                tail_energy / total_energy
            } else {
                0.0
            },
            precursor_energy_ratio: 0.0,
            dc_synthesized: !dc_coverage.measured,
            dc_source_frequency_hz: dc_coverage.source_frequency_hz,
            dc_magnitude: sipi_channel::DcMagnitudeExtrapolationV1 {
                method: if dc_coverage.measured {
                    sipi_channel::DcSynthesisMethodV1::Measured
                } else {
                    sipi_channel::DcSynthesisMethodV1::LinearPhaseDeembedded
                },
                points_used: cascaded_network.sample_count(),
                value: dc_gain_val.abs(),
                phase_fit_deg: if dc_gain_val < 0.0 { 180.0 } else { 0.0 },
                group_delay_s: model.delay_s,
                points_used_phase: cascaded_network.sample_count(),
                aliased_steps: 0,
                largest_phase_step_deg: 0.0,
            },
        };
        let diag = Some(json!({
            "order": model.metrics.order,
            "extracted_delay_s": model.delay_s,
            "direct_term": model.direct_term * power_scale,
            "dc_gain": model.dc_gain() * power_scale,
            "power_passivity_scale": power_scale,
            "rms_error": model.metrics.rms_error * power_scale,
            "relative_rms_error": model.metrics.relative_rms_error,
            "magnitude_rms_error": model.metrics.magnitude_rms_error * power_scale,
            "max_abs_error": model.metrics.max_abs_error * power_scale,
            "dc_abs_error": model.metrics.dc_abs_error.map(|e| e * power_scale),
            "max_passivity_gain": model.metrics.max_passivity_gain,
            "passivity_enforced": model.metrics.passivity_enforced,
            "passivity_iterations": model.metrics.passivity_iterations,
            "causality_projection_applied": model.metrics.causality_projection_applied,
            "all_poles_strictly_stable": model.metrics.all_poles_strictly_stable,
            "kernel_samples": k.len(),
        }));
        (k, metrics, diag)
    } else {
        let (k, km) = spectrum_to_discrete_kernel(
            cascaded_network.frequencies(),
            &loaded_transfer,
            SipiSeconds::try_new(dt).unwrap(),
            config.apply_raised_cosine_window,
            impulse_len,
        )
        .map_err(|e| invalid(format!("spectrum to kernel IFFT failed: {e}")))?;
        (k, km, None)
    };

    let impulse_v_per_s = kernel.iter().map(|&v| v / dt).collect::<Vec<_>>();

    let channel_response = ChannelResponseV1 {
        sample_interval: Seconds(dt),
        impulse_response_volts_per_second: impulse_v_per_s,
        source_impedance: Ohms(config.source_impedance),
        load_impedance: Ohms(config.load_impedance),
    };

    let mut direct_input = input.clone();
    direct_input.channel = ChannelInputV1::ImpulseResponse(channel_response);

    // Run native link simulation (PRBS, TX FFE, RX CTLE, FFE, DFE/CDR)
    let mut output = simulate_native_v1(&direct_input).map_err(NativeSimulationError::from)?;
    // If aggressors are configured, compute induced crosstalk noise and superpose
    if let Some(aggressor_list) = &config.aggressors {
        if !aggressor_list.is_empty() {
            let nominal_ui = dt * input.timebase.samples_per_ui as f64;
            let mut agg_noises = Vec::with_capacity(aggressor_list.len());

            for agg in aggressor_list {
                let xtalk_net = resolve_aggressor_channel(agg, base_dir, ref_z, &simulation_grid)?;
                let xtalk_transfer = calculate_loaded_voltage_transfer(&xtalk_net, source_term, load_term)
                    .map_err(|e| invalid(format!("aggressor {} transfer calculation failed: {e:?}", agg.name)))?;

                let xtalk_kernel = if use_idem_state_space {
                    let power_scale = (config.load_impedance / config.source_impedance).sqrt();
                    let norm_xtalk = xtalk_transfer
                        .iter()
                        .map(|&h| h / power_scale)
                        .collect::<Vec<_>>();
                    let xtalk_model = fit_delay_vf_scalar_v1(
                        xtalk_net.frequencies(),
                        &norm_xtalk,
                        &DelayVfConfigV1::default(),
                    )
                    .map_err(|e| {
                        invalid(format!("aggressor {} IdEM Delay-VF fit failed: {e:?}", agg.name))
                    })?;
                    let max_len = config
                        .impulse_length
                        .map(|l| ((l / dt).round() as usize).clamp(64, 32768))
                        .unwrap_or_else(|| sample_count.clamp(2048, 32768));
                    let mut k = xtalk_model
                        .foh_discrete_kernel(dt, max_len, 1.0e-8)
                        .map_err(|e| {
                            invalid(format!("aggressor {} IdEM FOH kernel failed: {e:?}", agg.name))
                        })?;
                    for v in &mut k {
                        *v *= power_scale;
                    }
                    k
                } else {
                    let (k, _) = spectrum_to_discrete_kernel(
                        xtalk_net.frequencies(),
                        &xtalk_transfer,
                        SipiSeconds::try_new(dt).unwrap(),
                        config.apply_raised_cosine_window,
                        impulse_len,
                    )
                    .map_err(|e| invalid(format!("aggressor {} IFFT failed: {e:?}", agg.name)))?;
                    k
                };

                let xtalk_impulse_v_per_s = xtalk_kernel.iter().map(|&v| v / dt).collect::<Vec<_>>();
                let agg_tx = crate::generate_aggressor_waveform(
                    agg,
                    nominal_ui,
                    dt,
                    sample_count,
                    input.tx.amplitude.0,
                )
                .map_err(|e| invalid(format!("aggressor {} waveform generation failed: {e:?}", agg.name)))?;

                let agg_noise = crate::calculate_induced_crosstalk_noise(
                    &agg_tx,
                    &xtalk_impulse_v_per_s,
                    dt,
                )
                .map_err(|e| invalid(format!("aggressor {} noise convolution failed: {e:?}", agg.name)))?;

                agg_noises.push((agg, agg_noise));
            }

            let clean_rx_wave = output.arrays.get("rx_output_v").cloned().unwrap_or_default();
            let (total_xtalk, xtalk_metrics) = crate::evaluate_crosstalk_metrics(
                &agg_noises.iter().map(|(cfg, wave)| (*cfg, wave.clone())).collect::<Vec<_>>(),
                &clean_rx_wave,
            );

            // Record clean vs with-crosstalk waveforms
            output.arrays.insert("rx_output_clean_v".into(), clean_rx_wave);
            output.arrays.insert("crosstalk_noise_v".into(), total_xtalk.clone());

            // Superpose crosstalk noise onto rx_output_v
            if let Some(rx_wave) = output.arrays.get_mut("rx_output_v") {
                for (v, n) in rx_wave.iter_mut().zip(&total_xtalk) {
                    *v += n;
                }
            }
            if let Some(chan_wave) = output.arrays.get_mut("channel_output_v") {
                for (v, n) in chan_wave.iter_mut().zip(&total_xtalk) {
                    *v += n;
                }
            }

            // Insert metrics
            output.metrics.insert("crosstalk_rms_v".into(), xtalk_metrics.total_rms_v);
            output.metrics.insert("crosstalk_peak_to_peak_v".into(), xtalk_metrics.total_peak_to_peak_v);
            output.metrics.insert("crosstalk_scr_db".into(), xtalk_metrics.signal_to_crosstalk_ratio_db);
            output.metrics.insert("crosstalk_aggressor_count".into(), aggressor_list.len() as f64);

            for summary in &xtalk_metrics.aggressor_summaries {
                output.metrics.insert(format!("crosstalk_{}_rms_v", summary.name), summary.rms_voltage_v);
                output.metrics.insert(format!("crosstalk_{}_p2p_v", summary.name), summary.peak_to_peak_v);
            }
        }
    }

    // Prepare telemetry arrays
    let freqs_hz = cascaded_network.frequencies().iter().map(|f| f.get()).collect::<Vec<_>>();
    let s11_re = cascaded_network.samples().iter().map(|s| s.s11.real()).collect::<Vec<_>>();
    let s11_im = cascaded_network.samples().iter().map(|s| s.s11.imaginary()).collect::<Vec<_>>();
    let s21_re = cascaded_network.samples().iter().map(|s| s.s21.real()).collect::<Vec<_>>();
    let s21_im = cascaded_network.samples().iter().map(|s| s.s21.imaginary()).collect::<Vec<_>>();
    let s12_re = cascaded_network.samples().iter().map(|s| s.s12.real()).collect::<Vec<_>>();
    let s12_im = cascaded_network.samples().iter().map(|s| s.s12.imaginary()).collect::<Vec<_>>();
    let s22_re = cascaded_network.samples().iter().map(|s| s.s22.real()).collect::<Vec<_>>();
    let s22_im = cascaded_network.samples().iter().map(|s| s.s22.imaginary()).collect::<Vec<_>>();

    let loaded_h_re = loaded_transfer.iter().map(|c| c.re).collect::<Vec<_>>();
    let loaded_h_im = loaded_transfer.iter().map(|c| c.im).collect::<Vec<_>>();

    let max_f = freqs_hz[freqs_hz.len() - 1];
    let windowed_h_re = loaded_transfer
        .iter()
        .zip(&freqs_hz)
        .map(|(c, &f)| {
            let w = if config.apply_raised_cosine_window && max_f > 0.0 {
                0.5 * (1.0 + (std::f64::consts::PI * f / max_f).cos())
            } else {
                1.0
            };
            c.re * w
        })
        .collect::<Vec<_>>();
    let windowed_h_im = loaded_transfer
        .iter()
        .zip(&freqs_hz)
        .map(|(c, &f)| {
            let w = if config.apply_raised_cosine_window && max_f > 0.0 {
                0.5 * (1.0 + (std::f64::consts::PI * f / max_f).cos())
            } else {
                1.0
            };
            c.im * w
        })
        .collect::<Vec<_>>();

    output.arrays.insert("touchstone_frequency_hz".into(), freqs_hz);
    output.arrays.insert("touchstone_s11_re".into(), s11_re);
    output.arrays.insert("touchstone_s11_im".into(), s11_im);
    output.arrays.insert("touchstone_s21_re".into(), s21_re);
    output.arrays.insert("touchstone_s21_im".into(), s21_im);
    output.arrays.insert("touchstone_s12_re".into(), s12_re);
    output.arrays.insert("touchstone_s12_im".into(), s12_im);
    output.arrays.insert("touchstone_s22_re".into(), s22_re);
    output.arrays.insert("touchstone_s22_im".into(), s22_im);
    output.arrays.insert("touchstone_loaded_h_re".into(), loaded_h_re);
    output.arrays.insert("touchstone_loaded_h_im".into(), loaded_h_im);
    output.arrays.insert("touchstone_windowed_h_re".into(), windowed_h_re);
    output.arrays.insert("touchstone_windowed_h_im".into(), windowed_h_im);

    // If multi-stage, export intermediate stage transmission
    if stages.len() > 1 {
        for (i, stage) in stages.iter().enumerate() {
            let s21_stage_re = stage.samples().iter().map(|s| s.s21.real()).collect::<Vec<_>>();
            let s21_stage_im = stage.samples().iter().map(|s| s.s21.imaginary()).collect::<Vec<_>>();
            output.arrays.insert(format!("touchstone_stage_{i}_{}_s21_re", stage.name()), s21_stage_re);
            output.arrays.insert(format!("touchstone_stage_{i}_{}_s21_im", stage.name()), s21_stage_im);
        }
    }

    let stage_metadata = stage_diagnostics.clone();
    let dfe_invariance_diagnostic = if let Some(dfe_cfg) = &input.rx.dfe {
        if let Some(end_ui) = dfe_cfg.training_end_ui {
            if let (Some(weights_flat), Some(clock_times)) = (
                output.arrays.get("dfe_tap_weights_v"),
                output.arrays.get("dfe_clock_times_s"),
            ) {
                let n_taps = input.rx.dfe_taps as usize;
                let end_idx = (end_ui as usize).min(clock_times.len());
                let frozen_weights = (0..n_taps)
                    .map(|t| weights_flat.get(end_idx * n_taps + t).copied().unwrap_or(0.0))
                    .collect::<Vec<_>>();
                let mut max_drift = 0.0_f64;
                for k in end_idx..clock_times.len() {
                    for t in 0..n_taps {
                        let w = weights_flat.get(k * n_taps + t).copied().unwrap_or(0.0);
                        let drift = (w - frozen_weights[t]).abs();
                        if drift > max_drift {
                            max_drift = drift;
                        }
                    }
                }
                Some(json!({
                    "checked": true,
                    "training_end_ui": end_ui,
                    "passes_invariance": max_drift == 0.0,
                    "maximum_drift": max_drift,
                }))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };


    // S21 at f = 0 of the assembled network, read back from the grid the
    // kernel consumed, so `dc_magnitude_extrapolation.value` is the number the
    // impulse response has to sum to (for matched terminations). Signed: a DC
    // gain that came out negative is exactly the defect this records.
    let cascaded_s21_dc = cascaded_network
        .samples()
        .first()
        .map(|sample| sample.s21.real())
        .unwrap_or(f64::NAN);
    let active_policy = if use_idem_state_space {
        IDEM_STATE_SPACE_POLICY_V1
    } else {
        TOUCHSTONE_CHANNEL_POLICY_V1
    };
    let causality_status = if use_idem_state_space {
        "CausalDelayVfStateSpaceFoh"
    } else {
        "NotAssessedFiniteBandPeriodicDft"
    };
    let backend_name = if use_idem_state_space {
        "rust_channel_idem_state_space"
    } else {
        "rust_channel_touchstone_network"
    };

    let diagnostics_json = json!({
        "touchstone_network": {
            "policy": active_policy,
            "acceptance": false,
            "stage_count": stages.len(),
            "stages": stage_metadata,
            "frequency_grid_coverage": {
                "is_uniform": grid_diag.is_uniform,
                "frequency_step_hz": grid_diag.frequency_step_hz,
                // `has_dc` is a property of the simulation grid (it always starts
                // at 0 Hz). `dc_synthesized` is the honest statement about the
                // data: true when no measured file point sits at f = 0, so the
                // 0 Hz bin was extrapolated from the lowest measured magnitudes
                // after the fitted linear delay was removed (see
                // `dc_magnitude_extrapolation`).
                "has_dc": grid_diag.has_dc,
                "dc_measured": dc_coverage.measured,
                "dc_synthesized": !dc_coverage.measured,
                "dc_source_frequency_hz": dc_coverage.source_frequency_hz,
                // `dc_method` keeps its historical label so existing readers do
                // not break; `dc_magnitude_extrapolation` below states exactly
                // what was done and lets the value be recomputed.
                "dc_method": if dc_coverage.measured {
                    "measured_f=0"
                } else {
                    "lowest_measured_frequency_held_at_dc"
                },
                "dc_magnitude_extrapolation": {
                    "method": if dc_coverage.measured {
                        sipi_channel::DcSynthesisMethodV1::Measured.as_str()
                    } else {
                        // The label above is historical; this is what actually
                        // happened: the linear delay ramp was fitted and
                        // removed before the magnitude was extrapolated.
                        "linear_phase_deembedded_extrapolation"
                    },
                    // The kernel sees the assembled grid, which already carries
                    // the synthesized f = 0 bin; the points actually used are
                    // recorded per stage below.
                    "points_used": dc_coverage
                        .stage_records
                        .iter()
                        .flatten()
                        .map(|record| record.parameters.iter().map(|p| p.points_used).max().unwrap_or(0))
                        .max()
                        .unwrap_or(kernel_metrics.dc_magnitude.points_used),
                    "points_used_phase": dc_coverage
                        .stage_records
                        .iter()
                        .flatten()
                        .map(|record| record.parameters.iter().map(|p| p.points_used_phase).max().unwrap_or(0))
                        .max()
                        .unwrap_or(kernel_metrics.dc_magnitude.points_used_phase),
                    // |S21(0)| of the cascaded network — the quantity the
                    // impulse response must sum to when the source and load
                    // are matched. Recomputed from the per-stage S values below.
                    "value": cascaded_s21_dc,
                    // The DC limit is real, so the phase written into the bin is
                    // zero. What the delay de-embedding recovered is phi_0 of
                    // the fitted ramp; a lossless line gives phi_0 = 0.
                    "phase_deg": 0.0,
                    "phase_fit_deg": dc_coverage
                        .stage_records
                        .iter()
                        .flatten()
                        .map(|record| record.parameters[2].phase_fit_deg)
                        .next()
                        .unwrap_or(kernel_metrics.dc_magnitude.phase_fit_deg),
                    "group_delay_s": dc_coverage
                        .stage_records
                        .iter()
                        .flatten()
                        .map(|record| record.parameters[2].group_delay_s)
                        .next()
                        .unwrap_or(kernel_metrics.dc_magnitude.group_delay_s),
                    // |H(0)| actually written into the kernel's DC bin, i.e.
                    // after the source and load terminations.
                    "loaded_transfer_value": kernel_metrics.dc_magnitude.value,
                    "source_frequency_hz": dc_coverage.source_frequency_hz,
                    "points_used_rule": format!(
                        "linear least squares through |S| at the lowest {n} measured frequencies, evaluated at f = 0; \
                         linear phase phi(f) = phi_0 - 360*tau*f fitted on the lowest {p} measured points and removed first",
                        n = sipi_channel::DC_EXTRAPOLATION_POINT_LIMIT,
                        p = sipi_channel::DC_PHASE_POINT_LIMIT
                    ),
                    "stages": dc_coverage.stage_records.iter().zip(&stage_diagnostics).map(|(record, stage)| {
                        match record {
                            Some(record) => json!({
                                "name": stage["name"],
                                "synthesized": record.synthesized,
                                "source_frequency_hz": record.source_frequency_hz,
                                "s11": dc_parameter_json(record.parameters[0], record.values[0]),
                                "s12": dc_parameter_json(record.parameters[1], record.values[1]),
                                "s21": dc_parameter_json(record.parameters[2], record.values[2]),
                                "s22": dc_parameter_json(record.parameters[3], record.values[3]),
                            }),
                            None => json!({
                                "name": stage["name"],
                                "synthesized": false,
                                "reason": "analytic stage evaluated at f = 0 exactly",
                            }),
                        }
                    }).collect::<Vec<_>>(),
                },
                "min_frequency_hz": grid_diag.min_frequency_hz,
                "max_frequency_hz": grid_diag.max_frequency_hz,
                "nyquist_frequency_hz": grid_diag.nyquist_frequency_hz,
                "nyquist_coverage_ratio": grid_diag.nyquist_coverage_ratio,
                "nyquist_adequate": grid_diag.nyquist_adequate,
            },
            "passivity": {
                "passes_bound": passivity_diag.passes_bound,
                "maximum_singular_value": passivity_diag.maximum_singular_value,
                "worst_frequency_hz": passivity_diag.worst_frequency_hz,
                "worst_index": passivity_diag.worst_index,
            },
            "reciprocity": {
                "passes_bound": reciprocity_diag.passes_bound,
                "maximum_difference": reciprocity_diag.maximum_difference,
                "worst_frequency_hz": reciprocity_diag.worst_frequency_hz,
                "worst_index": reciprocity_diag.worst_index,
            },
            "causality": {
                "status": causality_status,
                "precursor_energy_ratio": kernel_metrics.precursor_energy_ratio,
                "tail_energy_ratio": kernel_metrics.tail_energy_ratio,
                "peak_index": kernel_metrics.peak_index,
                "peak_time_s": kernel_metrics.peak_time_s,
                "peak_value": kernel_metrics.peak_value,
                "diagnostic_only": !use_idem_state_space,
            },
            "idem_delay_vf": idem_diagnostics,
            "terminations": {
                "source_resistance_ohms": config.source_impedance,
                "source_capacitance_f": config.source_capacitance_f,
                "load_resistance_ohms": config.load_impedance,
                "load_capacitance_f": config.load_capacitance_f,
            },
            "dfe_training_invariance": dfe_invariance_diagnostic,
        }
    });

    write_simulation_artifacts_with_schema_and_backend(
        crate::runner::upstream_native_input(direct_input),
        input_file,
        output_dir,
        output,
        Some(diagnostics_json),
        TOUCHSTONE_RESULT_SCHEMA_V1,
        backend_name,
        None,
    )
}
