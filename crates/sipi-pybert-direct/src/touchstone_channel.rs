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
    PortMapV1, TerminationParamsV1, TwoPortSpectrumV1, assess_frequency_grid_coverage,
    calculate_loaded_voltage_transfer, cascade_network_stages,
    create_analytic_coupled_crosstalk_network, create_analytic_delay_network,
    create_analytic_mismatched_line_network, create_analytic_thru_network,
    evaluate_sampled_passivity, evaluate_sampled_reciprocity, four_port_to_differential_two_port,
    parse_touchstone_2port, parse_touchstone_4port, spectrum_to_discrete_kernel,
};
use sipi_types::{Hertz as SipiHertz, Ohms as SipiOhms, Seconds as SipiSeconds};

use crate::{
    ChannelInputV1, ChannelResponseV1, DirectRunError, DirectRunReport, ModulationV1,
    NativeSimulationError, Ohms, PatternV1, Seconds, SimulationInputV1, simulate_native_v1,
    strict_simulation_input_json, write_simulation_artifacts_with_schema_and_backend,
};

pub const TOUCHSTONE_CHANNEL_POLICY_V1: &str = "touchstone-network-v1";
pub const TOUCHSTONE_RESULT_SCHEMA_V1: &str = "sipi.channel.touchstone-result.v1";

fn invalid(message: impl Into<String>) -> DirectRunError {
    DirectRunError::Json(format!("touchstone network channel: {}", message.into()))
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

/// Complex linear interpolation of a measured stage onto the simulation grid.
///
/// Linear interpolation in frequency is exact at measured nodes and never
/// extrapolates above the measured band. Below the measured band the lowest
/// measured sample is held, using the same documented rule as DC synthesis
/// (`spectrum_to_discrete_kernel`): a passive interconnect transfer is smooth
/// near DC, so holding the nearest measured point is the least-assumption
/// estimate and it is counted in the diagnostics instead of being silent.
/// The residual is estimated against a Catmull-Rom cubic through the same
/// measured points, which reports how much the resampling actually smooths.
fn resample_stage_network(
    net: &TwoPortSpectrumV1,
    stage_name: &str,
    simulation_grid: &[SipiHertz],
) -> Result<(TwoPortSpectrumV1, Value), DirectRunError> {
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
        return Err(invalid(format!(
            "stage '{stage_name}' measures up to {last_measured} Hz but the simulation grid requests {grid_max} Hz; \
             set frequencyMaxHz at or below the measured band instead of extrapolating beyond the data"
        )));
    }

    let interpolate = |frequency: f64| -> (sipi_channel::TwoPortS, bool, bool) {
        // (value, is_exact_measured_node, is_held_below_band)
        if frequency <= first_measured {
            return (
                samples[0],
                frequency.to_bits() == first_measured.to_bits(),
                frequency > 0.0,
            );
        }
        let last_index = measured.len() - 1;
        if frequency >= last_measured {
            return (samples[last_index], true, false);
        }
        let upper = measured.partition_point(|point| point.get() <= frequency);
        let lower = upper - 1;
        if measured[lower].get().to_bits() == frequency.to_bits() {
            return (samples[lower], true, false);
        }
        let f0 = measured[lower].get();
        let f1 = measured[upper].get();
        let t = (frequency - f0) / (f1 - f0);
        let lerp = |a: sipi_types::Complex64, b: sipi_types::Complex64| {
            sipi_types::Complex64::try_new(
                a.real() + (b.real() - a.real()) * t,
                a.imaginary() + (b.imaginary() - a.imaginary()) * t,
            )
            .expect("linear interpolation of finite measured values stays finite")
        };
        let value = sipi_channel::TwoPortS {
            s11: lerp(samples[lower].s11, samples[upper].s11),
            s12: lerp(samples[lower].s12, samples[upper].s12),
            s21: lerp(samples[lower].s21, samples[upper].s21),
            s22: lerp(samples[lower].s22, samples[upper].s22),
        };
        (value, false, false)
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
    let mut held_below_band_points = 0_usize;
    let mut max_error = 0.0_f64;
    let mut error_measured = false;
    for &frequency in simulation_grid {
        let f = frequency.get();
        let (value, exact, held) = interpolate(f);
        exact_points += usize::from(exact);
        interpolated_points += usize::from(!exact && !held);
        held_below_band_points += usize::from(held);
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
    let diagnostic = json!({
        "method": "linear_complex_in_frequency",
        "measured_points": measured.len(),
        "measured_min_hz": first_measured,
        "measured_max_hz": last_measured,
        "simulation_points": simulation_grid.len(),
        "exact_points": exact_points,
        "interpolated_points": interpolated_points,
        "held_below_band_points": held_below_band_points,
        "held_below_band_rule": "lowest measured sample is held below the measured band",
        "max_measured_gap_hz": max_gap,
        "max_measured_gap_bins": if grid_step > 0.0 { Some(max_gap / grid_step) } else { None },
        "max_abs_error_estimate": if error_measured { Some(max_error) } else { None },
        "error_estimate_method": "max |linear - catmull_rom| over grid points",
    });
    let network = TwoPortSpectrumV1::try_new(
        stage_name,
        net.reference_impedance(),
        simulation_grid.to_vec(),
        resampled,
    )
    .map_err(|e| invalid(format!("resampling stage '{stage_name}' failed: {e}")))?;
    Ok((network, diagnostic))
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
) -> Result<(Vec<SipiHertz>, Vec<AssembledStageV1>, DcCoverageV1), DirectRunError> {
    let mut loaded: Vec<Option<(TwoPortSpectrumV1, String)>> = Vec::with_capacity(specs.len());
    for spec in specs {
        loaded.push(if is_file_stage(spec) {
            Some(load_touchstone_stage(spec, base_dir)?)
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
    // A grid point below every measured file band has no measured DC: the
    // lowest measured sample is held there, which is a synthesis and must be
    // reported as such.
    let dc_coverage = match measured_min_hz {
        Some(first) if first > 0.0 => DcCoverageV1 {
            measured: false,
            source_frequency_hz: first,
        },
        _ => DcCoverageV1 {
            measured: true,
            source_frequency_hz: 0.0,
        },
    };
    let mut last_bin = if df > 0.0 {
        (effective_max_hz / df + 1e-9).floor() as usize
    } else {
        requested_last_bin
    };
    last_bin = last_bin.min(requested_last_bin);
    if last_bin == 0 {
        return Err(invalid(
            "the measured Touchstone band is narrower than one frequency step; lower frequencyStepHz or supply a wider sweep",
        ));
    }
    let simulation_grid = (0..=last_bin)
        .map(|i| SipiHertz::try_new(i as f64 * df).expect("finite grid point"))
        .collect::<Vec<_>>();

    let mut stages = Vec::with_capacity(specs.len());
    for (spec, entry) in specs.iter().zip(loaded) {
        match entry {
            Some((net, effective_map)) => {
                let (network, resampling) = resample_stage_network(&net, &spec.name, &simulation_grid)?;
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
                let network = build_analytic_stage(spec, ref_z, &simulation_grid)?;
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
    Ok((simulation_grid, stages, dc_coverage))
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
        let (network, _) = resample_stage_network(&net, &agg.name, simulation_grid)?;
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

    let specs = stage_specs(&config)?;
    let (_simulation_grid, stages, _dc_coverage) =
        assemble_stages(&specs, base_dir, ref_z, df, last_bin)?;
    let stage_networks = stages
        .into_iter()
        .map(|stage| stage.network)
        .collect::<Vec<_>>();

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

    let impulse_len = config.impulse_length.map(|l| SipiSeconds::try_new(l).unwrap());
    let (kernel, _) = spectrum_to_discrete_kernel(
        cascaded_network.frequencies(),
        &loaded_transfer,
        SipiSeconds::try_new(dt).unwrap(),
        config.apply_raised_cosine_window,
        impulse_len,
    )
    .map_err(|e| invalid(format!("spectrum to kernel IFFT failed: {e}")))?;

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

    // Determine simulation frequency grid parameters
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

    // Assemble stages: either explicitly given stages, or single touchstone file/content.
    // File stages are resampled explicitly onto the simulation grid; the grid is
    // truncated to the narrowest measured band instead of extrapolating.
    let specs = stage_specs(&config)?;
    let (simulation_grid, assembled, dc_coverage) =
        assemble_stages(&specs, base_dir, ref_z, df, last_bin)?;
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

    // Single final FD-to-TD transformation
    let impulse_len = config.impulse_length.map(|l| SipiSeconds::try_new(l).unwrap());
    let (kernel, kernel_metrics) = spectrum_to_discrete_kernel(
        cascaded_network.frequencies(),
        &loaded_transfer,
        SipiSeconds::try_new(dt).unwrap(),
        config.apply_raised_cosine_window,
        impulse_len,
    )
    .map_err(|e| invalid(format!("spectrum to kernel IFFT failed: {e}")))?;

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

                let (xtalk_kernel, _) = spectrum_to_discrete_kernel(
                    xtalk_net.frequencies(),
                    &xtalk_transfer,
                    SipiSeconds::try_new(dt).unwrap(),
                    config.apply_raised_cosine_window,
                    impulse_len,
                )
                .map_err(|e| invalid(format!("aggressor {} IFFT failed: {e:?}", agg.name)))?;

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

    let stage_metadata = stage_diagnostics;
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


    let diagnostics_json = json!({
        "touchstone_network": {
            "policy": TOUCHSTONE_CHANNEL_POLICY_V1,
            "acceptance": false,
            "stage_count": stages.len(),
            "stages": stage_metadata,
            "frequency_grid_coverage": {
                "is_uniform": grid_diag.is_uniform,
                "frequency_step_hz": grid_diag.frequency_step_hz,
                // `has_dc` is a property of the simulation grid (it always starts
                // at 0 Hz). `dc_synthesized` is the honest statement about the
                // data: true when no measured file point sits at f = 0, so the
                // 0 Hz bin is the lowest measured sample held there.
                "has_dc": grid_diag.has_dc,
                "dc_measured": dc_coverage.measured && !kernel_metrics.dc_synthesized,
                "dc_synthesized": !dc_coverage.measured || kernel_metrics.dc_synthesized,
                "dc_source_frequency_hz": if dc_coverage.measured {
                    kernel_metrics.dc_source_frequency_hz
                } else {
                    dc_coverage.source_frequency_hz
                },
                "dc_method": if dc_coverage.measured && !kernel_metrics.dc_synthesized {
                    "measured_f=0"
                } else {
                    "lowest_measured_frequency_held_at_dc"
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
                "status": "NotAssessedFiniteBandPeriodicDft",
                "precursor_energy_ratio": kernel_metrics.precursor_energy_ratio,
                "tail_energy_ratio": kernel_metrics.tail_energy_ratio,
                "peak_index": kernel_metrics.peak_index,
                "peak_time_s": kernel_metrics.peak_time_s,
                "peak_value": kernel_metrics.peak_value,
                "diagnostic_only": true,
            },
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
        "rust_channel_touchstone_network",
        None,
    )
}
