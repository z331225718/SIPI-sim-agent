use std::process::{Command, Output};

use serde_json::Value;

fn cli(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sipi"))
        .args(arguments)
        .output()
        .unwrap()
}

fn result(output: &Output) -> Value {
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema"], "sipi.cli.response.v1");
    value["result"].clone()
}

#[cfg(not(feature = "pybert-direct-integration"))]
#[test]
fn default_build_does_not_advertise_or_execute_the_quarantined_candidate() {
    let commands = cli(&["commands", "--json"]);
    assert!(commands.status.success());
    assert!(!String::from_utf8_lossy(&commands.stdout).contains("channel.simulate"));
    let output = cli(&[
        "channel",
        "simulate",
        "missing.json",
        "--output-dir",
        "unused",
    ]);
    assert_eq!(output.status.code(), Some(4));
    assert!(result(&output).is_null());
}

#[cfg(feature = "pybert-direct-integration")]
mod native {
    use super::*;
    use sha2::{Digest, Sha256};
    use sipi_pybert_direct::run_sim_native_json;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    const TEMPLATE: &[u8] = include_bytes!("../../../examples/channel-native/metallic-line.json");
    const TEMPLATE_TOUCHSTONE: &[u8] =
        include_bytes!("../../../examples/channel-native/touchstone-network.json");
    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "sipi-native-channel-{}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn run(&self, bytes: &[u8], name: &str) -> Output {
            let request = self.0.join(format!("{name}.json"));
            fs::write(&request, bytes).unwrap();
            cli(&[
                "channel",
                "simulate",
                request.to_str().unwrap(),
                "--output-dir",
                self.0.join(name).to_str().unwrap(),
            ])
        }
        fn run_physical(&self, bytes: &[u8], name: &str) -> Output {
            let request = self.0.join(format!("{name}.json"));
            fs::write(&request, bytes).unwrap();
            cli(&[
                "channel",
                "simulate",
                request.to_str().unwrap(),
                "--output-dir",
                self.0.join(name).to_str().unwrap(),
                "--channel-policy",
                "physical-voltage-v1",
            ])
        }
        fn run_touchstone(&self, bytes: &[u8], name: &str) -> Output {
            let request = self.0.join(format!("{name}.json"));
            fs::write(&request, bytes).unwrap();
            cli(&[
                "channel",
                "simulate",
                request.to_str().unwrap(),
                "--output-dir",
                self.0.join(name).to_str().unwrap(),
                "--channel-policy",
                "touchstone-network-v1",
            ])
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            assert!(self.0.starts_with(std::env::temp_dir()));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn input() -> Value {
        serde_json::from_slice(TEMPLATE).unwrap()
    }

    fn csv(path: PathBuf) -> (Vec<String>, Vec<Vec<f64>>) {
        let text = fs::read_to_string(path).unwrap();
        let mut lines = text.lines();
        let header = lines
            .next()
            .unwrap()
            .split(',')
            .map(str::to_string)
            .collect();
        let rows = lines
            .map(|line| {
                line.split(',')
                    .map(|number| number.parse::<f64>().unwrap())
                    .collect()
            })
            .collect();
        (header, rows)
    }

    #[test]
    fn init_help_and_discovery_are_self_contained_and_do_not_overwrite() {
        let root = Temp::new();
        let request = root.0.join("request with spaces.json");
        let initialized = cli(&["channel", "init", request.to_str().unwrap()]);
        assert!(initialized.status.success(), "{initialized:?}");
        assert!(initialized.stderr.is_empty());
        assert_eq!(fs::read(&request).unwrap(), TEMPLATE);
        assert!(
            !cli(&["channel", "init", request.to_str().unwrap()])
                .status
                .success()
        );
        assert_eq!(fs::read(&request).unwrap(), TEMPLATE);
        let help = cli(&["channel", "help"]);
        assert!(help.status.success());
        assert_eq!(result(&help)["backend"], "in_process_sipi_pybert_direct");
        for command in ["commands", "protocols"] {
            let output = cli(&[command, "--json"]);
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("channel.simulate"));
        }
    }

    #[test]
    fn real_metallic_simulation_matches_owning_workflow_and_exports_every_csv_sample() {
        let root = Temp::new();
        let actual = root.run(TEMPLATE, "metallic");
        assert!(actual.status.success(), "{actual:?}");
        assert!(actual.stderr.is_empty());
        let receipt = result(&actual);
        assert_eq!(receipt["acceptance"], false);
        assert_eq!(receipt["waveform_samples"], 8192);
        let out = root.0.join("metallic");
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(out.join("receipt.json")).unwrap()).unwrap(),
            receipt
        );
        let expected = run_sim_native_json(
            TEMPLATE,
            &root.0.join("metallic.json"),
            &root.0.join("owner"),
        )
        .unwrap();
        for artifact in ["meta.json", "arrays.npz"] {
            assert_eq!(
                fs::read(out.join(artifact)).unwrap(),
                fs::read(root.0.join("owner").join(artifact)).unwrap(),
                "{artifact}"
            );
        }
        let (header, rows) = csv(out.join("waveforms.csv"));
        assert_eq!(rows.len(), 8192);
        for (column, name) in header.iter().enumerate() {
            let native = &expected.output.arrays[name];
            for (index, row) in rows.iter().enumerate() {
                assert_eq!(
                    row[column].to_bits(),
                    native[index].to_bits(),
                    "{name}[{index}]"
                );
            }
        }
        let (_, rows) = csv(out.join("channel-impulse.csv"));
        let kernel = &expected.output.arrays["channel_impulse_v_per_v"];
        assert_eq!(rows.len(), kernel.len());
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(
                row[0],
                index as f64 * expected.input.timebase.sample_interval.0
            );
            assert_eq!(row[1].to_bits(), kernel[index].to_bits());
        }
        for (name, identity) in receipt["artifacts"].as_object().unwrap() {
            let bytes = fs::read(out.join(name)).unwrap();
            assert_eq!(identity["byte_length"], bytes.len());
            assert_eq!(identity["sha256"], format!("{:x}", Sha256::digest(bytes)));
        }
        let executable = fs::read(env!("CARGO_BIN_EXE_sipi")).unwrap();
        assert_eq!(
            receipt["executable"]["sha256"],
            format!("{:x}", Sha256::digest(executable))
        );
        let html = fs::read_to_string(out.join("report.html")).unwrap();
        assert_eq!(html.matches("<polyline ").count(), 5);
        assert!(html.contains("script-src 'self'"));
        assert!(!html.contains("script-src 'unsafe-inline'"));
        assert!(html.contains("<script src=\"channel-report.js\" defer></script>"));
        assert!(html.contains("Samples 0..511 of 8192"));
        let data = html
            .split_once("<script type=\"application/json\" id=\"channel-data\">")
            .unwrap()
            .1
            .split_once("</script>")
            .unwrap()
            .0;
        let data_json = data;
        let data: Value = serde_json::from_str(data_json).unwrap();
        for (key, names) in [
            (
                "waveform",
                vec![
                    "tx_waveform_v",
                    "channel_output_v",
                    "rx_input_v",
                    "rx_output_v",
                ],
            ),
            ("impulse", vec!["channel_impulse_v_per_v"]),
        ] {
            let expected_columns = names
                .iter()
                .map(|name| &expected.output.arrays[*name])
                .collect::<Vec<_>>();
            assert!(data_json.contains(&format!(
                "\"columns\":{}",
                serde_json::to_string(&expected_columns).unwrap()
            )));
            for (column, name) in names.into_iter().enumerate() {
                let actual = data[key]["columns"][column].as_array().unwrap();
                let expected_values = &expected.output.arrays[name];
                assert_eq!(actual.len(), expected_values.len());
            }
        }
        assert_eq!(data["waveform"]["time"].as_array().unwrap().len(), 8192);
        assert_eq!(
            receipt["report_data_policy"],
            "all_waveform_and_impulse_samples_embedded; original_f64; at_most_4096_contiguous_samples_per_view; no_decimation"
        );
        assert!(
            expected.output.arrays["channel_output_v"]
                .iter()
                .any(|value| value.abs() > 0.01)
        );
    }

    #[test]
    fn explicit_bits_use_the_owning_serialized_field_and_reject_ambiguous_aliases() {
        let root = Temp::new();
        let mut request = input();
        request["timebase"]["nbits"] = 8.into();
        request["pattern"] = serde_json::json!({
            "kind": "explicit_bits", "bit_count": 8, "bits": [0, 1, 1, 0, 1, 0, 0, 1]
        });
        let bytes = serde_json::to_vec(&request).unwrap();
        let parsed: sipi_pybert_direct::SimulationInputV1 = serde_json::from_slice(&bytes).unwrap();
        let serialized = serde_json::to_vec(&parsed).unwrap();
        assert!(sipi_pybert_direct::strict_simulation_input_json(&serialized).is_ok());
        let actual = root.run(&bytes, "explicit");
        assert!(actual.status.success(), "{actual:?}");
        let (_, rows) = csv(root.0.join("explicit/waveforms.csv"));
        assert_eq!(rows.len(), 128);
        for (index, row) in rows.iter().enumerate() {
            let bit = [0, 1, 1, 0, 1, 0, 0, 1][index / 16];
            assert_eq!(row[1], f64::from(2 * bit - 1) * 0.5);
        }
        request["pattern"]["bitCount"] = 8.into();
        let duplicate_alias = root.run(&serde_json::to_vec(&request).unwrap(), "alias");
        assert_eq!(duplicate_alias.status.code(), Some(2));
        request["pattern"]
            .as_object_mut()
            .unwrap()
            .remove("bit_count");
        let camel_only = root.run(&serde_json::to_vec(&request).unwrap(), "camel");
        assert_eq!(camel_only.status.code(), Some(2));
    }

    #[test]
    fn equalization_and_impulse_inputs_are_not_replaced_with_a_channel_only_toy() {
        let root = Temp::new();
        let mut request = input();
        request["timebase"]["nbits"] = 32.into();
        request["channel"] = serde_json::json!({"kind": "impulse_response", "value": {
            "sampleInterval": 1.953125e-12, "impulseResponseVoltsPerSecond": [512e9, 128e9], "sourceImpedance": 50, "loadImpedance": 50
        }});
        request["tx"]["ffe"] =
            serde_json::json!({"enabled": true, "weights": [0.8, -0.2], "cursorPosition": 0});
        request["rx"]["ffe"] =
            serde_json::json!({"enabled": true, "weights": [1.0, -0.15], "cursorPosition": 0});
        let bytes = serde_json::to_vec(&request).unwrap();
        let output = root.run(&bytes, "eq");
        assert!(output.status.success(), "{output:?}");
        let expected =
            run_sim_native_json(&bytes, &root.0.join("eq.json"), &root.0.join("owner")).unwrap();
        assert_eq!(
            fs::read(root.0.join("eq/arrays.npz")).unwrap(),
            fs::read(expected.arrays_path).unwrap()
        );
        assert_ne!(
            expected.output.arrays["rx_input_v"],
            expected.output.arrays["rx_output_v"]
        );
    }

    #[test]
    fn bad_requests_fail_without_a_success_receipt_or_old_run_damage() {
        let root = Temp::new();
        let mut unknown = input();
        unknown["silentFallback"] = true.into();
        let mut invalid_time = input();
        invalid_time["timebase"]["sampleInterval"] = 0.into();
        let mut unsupported = input();
        unsupported["externalModels"] = serde_json::json!([{"kind":"ami", "capability":"getwave"}]);
        let mut limited = input();
        limited["limits"]["maxTotalSamples"] = 1.into();
        for (name, bytes, code) in [
            ("malformed", b"{".to_vec(), 2),
            ("unknown", serde_json::to_vec(&unknown).unwrap(), 2),
            ("time", serde_json::to_vec(&invalid_time).unwrap(), 2),
            ("external", serde_json::to_vec(&unsupported).unwrap(), 4),
            ("limit", serde_json::to_vec(&limited).unwrap(), 5),
            (
                "duplicate",
                String::from_utf8(TEMPLATE.to_vec())
                    .unwrap()
                    .replacen("\"runId\":", "\"runId\":\"first\",\"runId\":", 1)
                    .into_bytes(),
                2,
            ),
        ] {
            let output = root.run(&bytes, name);
            assert_eq!(output.status.code(), Some(code), "{name}: {output:?}");
            assert!(!root.0.join(name).join("receipt.json").exists());
            assert!(
                !String::from_utf8_lossy(&output.stderr)
                    .contains(&root.0.to_string_lossy().to_string())
            );
        }
        let out = root.0.join("existing");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("meta.json"), "retain prior run").unwrap();
        assert!(!root.run(TEMPLATE, "existing").status.success());
        assert_eq!(
            fs::read_to_string(out.join("meta.json")).unwrap(),
            "retain prior run"
        );
        assert!(!out.join("receipt.json").exists());
    }

    #[test]
    fn usage_is_strict_and_report_escapes_caller_text() {
        for args in [
            vec!["channel", "help", "extra"],
            vec!["channel", "init"],
            vec![
                "channel",
                "simulate",
                "x",
                "--output-dir",
                "y",
                "--output-dir",
                "z",
            ],
        ] {
            assert_eq!(cli(&args).status.code(), Some(64));
        }
        let root = Temp::new();
        let mut request = input();
        request["runId"] = "<script>alert('x')</script> & evidence".into();
        let output = root.run(&serde_json::to_vec(&request).unwrap(), "escaped");
        assert!(output.status.success(), "{output:?}");
        let html = fs::read_to_string(root.0.join("escaped/report.html")).unwrap();
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn request_size_is_bounded_before_simulation() {
        let root = Temp::new();
        let output = root.run(&vec![b' '; 16 * 1024 * 1024 + 1], "oversize");
        assert_eq!(output.status.code(), Some(2));
        assert!(!root.0.join("oversize").exists());
    }

    #[test]
    fn copied_executable_simulates_outside_checkout_without_build_or_python_tools() {
        let root = Temp::new();
        let executable = root.0.join(if cfg!(windows) { "sipi.exe" } else { "sipi" });
        fs::copy(env!("CARGO_BIN_EXE_sipi"), &executable).unwrap();
        let path = if cfg!(windows) {
            format!("{}\\System32", std::env::var("SystemRoot").unwrap())
        } else {
            String::new()
        };
        for arguments in [
            vec!["channel", "init", "request.json"],
            vec!["channel", "simulate", "request.json", "--output-dir", "run"],
            vec![
                "channel",
                "simulate",
                "request.json",
                "--output-dir",
                "physical-run",
                "--channel-policy",
                "physical-voltage-v1",
            ],
        ] {
            let output = Command::new(&executable)
                .args(arguments)
                .current_dir(&root.0)
                .env("PATH", &path)
                .env_remove("PYTHONPATH")
                .env_remove("PYTHONHOME")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(output.stderr.is_empty());
        }
        let receipt: Value =
            serde_json::from_slice(&fs::read(root.0.join("run/receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt["waveform_samples"], 8192);
        assert_eq!(receipt["backend"], "in_process_sipi_pybert_direct");
        let physical: Value =
            serde_json::from_slice(&fs::read(root.0.join("physical-run/receipt.json")).unwrap())
                .unwrap();
        assert_eq!(physical["channel_policy"], "physical-voltage-v1");
        assert_eq!(physical["waveform_samples"], 8192);
    }

    #[test]
    fn physical_voltage_keeps_absolute_delay_and_exports_the_owning_arrays() {
        let root = Temp::new();
        let mut request = input();
        let line = request["channel"]["value"].as_object_mut().unwrap();
        for key in [
            "skinEffectResistanceOhmPerM",
            "dcResistanceOhmPerM",
            "lossTangent",
            "sourceCapacitanceF",
            "loadCapacitanceF",
        ] {
            line.insert(key.into(), 0.0.into());
        }
        line.insert("propagationVelocityMPerS".into(), 200e6.into());
        line.insert("frequencyMaxHz".into(), 256e9.into());
        line.insert("applyRaisedCosineWindow".into(), false.into());
        let bytes = serde_json::to_vec(&request).unwrap();
        let actual = root.run_physical(&bytes, "delay");
        assert!(actual.status.success(), "{actual:?}");
        let receipt = result(&actual);
        assert_eq!(receipt["channel_policy"], "physical-voltage-v1");
        assert_eq!(receipt["channel_impulse_samples"], 512);
        let owner = sipi_pybert_direct::run_channel_physical_json(
            &bytes,
            &root.0.join("delay.json"),
            &root.0.join("owner-physical"),
        )
        .unwrap();
        for name in ["meta.json", "arrays.npz"] {
            assert_eq!(
                fs::read(root.0.join("delay").join(name)).unwrap(),
                fs::read(root.0.join("owner-physical").join(name)).unwrap()
            );
        }
        assert_eq!(owner.metadata["schema"], "sipi.channel.physical-result.v1");
        assert_eq!(
            owner.diagnostics["physical_channel"]["discarded_prefix_samples"],
            0
        );
        assert_eq!(
            owner.diagnostics["physical_channel"]["kernel_peak_time_s"],
            250e-12
        );
        let arrays = &owner.output.arrays;
        for (i, &y) in arrays["channel_output_v"].iter().enumerate() {
            let expected = if i < 128 {
                0.0
            } else {
                arrays["tx_waveform_v"][i - 128]
            };
            assert!(
                (y - expected).abs() < 1e-11,
                "sample {i}: {y} != {expected}"
            );
        }
        let (header, rows) = csv(root.0.join("delay/frequency-response.csv"));
        assert_eq!(rows.len(), 2049);
        let requested_step = request["channel"]["value"]["frequencyStepHz"]
            .as_f64()
            .unwrap();
        assert_eq!(
            owner.diagnostics["physical_channel"]["frequency_step_hz"]
                .as_f64()
                .unwrap()
                .to_bits(),
            requested_step.to_bits()
        );
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row[0].to_bits(), (i as f64 * requested_step).to_bits());
        }
        for (col, name) in header.iter().enumerate() {
            let key = if name == "frequency_hz" {
                "physical_channel_frequency_hz"
            } else {
                name
            };
            for (i, row) in rows.iter().enumerate() {
                assert_eq!(row[col].to_bits(), arrays[key][i].to_bits());
            }
        }
        for (name, identity) in receipt["artifacts"].as_object().unwrap() {
            let content = fs::read(root.0.join("delay").join(name)).unwrap();
            assert_eq!(identity["sha256"], format!("{:x}", Sha256::digest(content)));
        }
        request["tx"]["ffe"] =
            serde_json::json!({"enabled":true,"weights":[0.8,0.2],"cursorPosition":0});
        request["rx"]["ffe"] =
            serde_json::json!({"enabled":true,"weights":[1.0,-0.1],"cursorPosition":0});
        let eq = root.run_physical(&serde_json::to_vec(&request).unwrap(), "with-eq");
        assert!(eq.status.success(), "{eq:?}");
        let (_, waves) = csv(root.0.join("with-eq/waveforms.csv"));
        assert!(waves.iter().any(|row| (row[2] - row[3]).abs() > 0.01));
        assert!(waves.iter().any(|row| (row[3] - row[4]).abs() > 0.01));
    }

    #[test]
    fn physical_native_grid_uses_the_actual_nrz_duobinary_or_pam4_symbol_count() {
        let root = Temp::new();
        for (modulation, samples) in [("nrz", 2048), ("duo_binary", 2048), ("pam4", 1024)] {
            let mut request = input();
            request["timebase"]["nbits"] = 128.into();
            request["modulation"] = modulation.into();
            let line = request["channel"]["value"].as_object_mut().unwrap();
            for key in ["frequencyStepHz", "frequencyMaxHz", "impulseLength"] {
                line.insert(key.into(), Value::Null);
            }
            for key in [
                "lengthM",
                "skinEffectResistanceOhmPerM",
                "dcResistanceOhmPerM",
                "lossTangent",
                "sourceCapacitanceF",
                "loadCapacitanceF",
            ] {
                line.insert(key.into(), 0.0.into());
            }
            line.insert("applyRaisedCosineWindow".into(), false.into());
            let output = root.run_physical(&serde_json::to_vec(&request).unwrap(), modulation);
            assert!(output.status.success(), "{modulation}: {output:?}");
            let receipt = result(&output);
            assert_eq!(receipt["waveform_samples"], samples);
            assert_eq!(receipt["channel_impulse_samples"], samples);
            let (_, waveform) = csv(root.0.join(modulation).join("waveforms.csv"));
            for row in waveform {
                assert!((row[1] - row[2]).abs() < 1e-11);
            }
            let (_, impulse) = csv(root.0.join(modulation).join("channel-impulse.csv"));
            assert!((impulse[0][1] - 1.0).abs() < 1e-12);
            assert!(impulse[1..].iter().all(|row| row[1].abs() < 1e-12));
        }
    }

    #[test]
    fn physical_policy_rejects_ambiguous_grids_memory_and_nyquist_without_a_receipt() {
        let root = Temp::new();
        for (key, value) in [
            ("frequencyMaxHz", 64001e6),
            ("impulseLength", 16e-9),
            ("lossTangent", -0.01),
        ] {
            let mut request = input();
            request["channel"]["value"][key] = value.into();
            let output = root.run_physical(&serde_json::to_vec(&request).unwrap(), key);
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert!(!root.0.join(key).join("receipt.json").exists());
        }
        let mut request = input();
        request["limits"]["maxMemoryBytes"] = 1000.into();
        let output = root.run_physical(&serde_json::to_vec(&request).unwrap(), "memory");
        assert_eq!(output.status.code(), Some(5), "{output:?}");
        request = input();
        request["channel"]["value"]["frequencyMaxHz"] = 256e9.into();
        request["channel"]["value"]["applyRaisedCosineWindow"] = false.into();
        let output = root.run_physical(&serde_json::to_vec(&request).unwrap(), "nyquist");
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(!root.0.join("nyquist/receipt.json").exists());
        assert_eq!(
            cli(&[
                "channel",
                "simulate",
                "missing.json",
                "--output-dir",
                "unused",
                "--channel-policy",
                "unknown"
            ])
            .status
            .code(),
            Some(64)
        );
    }
    #[test]
    fn channel_init_supports_touchstone_network_template() {
        let root = Temp::new();
        let request = root.0.join("custom-touchstone.json");
        let output = cli(&[
            "channel",
            "init",
            request.to_str().unwrap(),
            "--template",
            "touchstone-network",
        ]);
        assert!(output.status.success(), "{output:?}");
        let res = result(&output);
        assert_eq!(res["template"], "touchstone-network-prbs9");
        assert_eq!(res["acceptance"], false);
        let bytes = fs::read(&request).unwrap();
        assert_eq!(bytes, TEMPLATE_TOUCHSTONE);
    }

    #[test]
    fn touchstone_network_policy_runs_analytic_cascade_and_generates_all_artifacts() {
        let root = Temp::new();
        let output = root.run_touchstone(TEMPLATE_TOUCHSTONE, "cascade_run");
        assert!(output.status.success(), "{output:?}");
        let res = result(&output);
        assert_eq!(res["status"], "complete");
        assert_eq!(res["channel_policy"], "touchstone-network-v1");
        assert_eq!(res["acceptance"], false);

        let dir = root.0.join("cascade_run");
        for name in [
            "request.json",
            "meta.json",
            "arrays.npz",
            "waveforms.csv",
            "channel-impulse.csv",
            "frequency-response.csv",
            "cascade-nodes.csv",
            "report.html",
            "channel-report.js",
            "receipt.json",
        ] {
            assert!(dir.join(name).is_file(), "missing artifact: {name}");
        }

        let (freq_headers, freq_rows) = csv(dir.join("frequency-response.csv"));
        assert_eq!(freq_headers[0], "frequency_hz");
        assert!(freq_headers.contains(&"touchstone_s21_re".to_string()));
        assert!(freq_headers.contains(&"touchstone_loaded_h_re".to_string()));
        assert_eq!(freq_rows.len(), 513); // 0 to 64 GHz at 125 MHz step
        assert_eq!(freq_rows[0].len(), freq_headers.len());

        let (node_headers, _) = csv(dir.join("cascade-nodes.csv"));
        assert_eq!(node_headers[0], "frequency_hz");
        assert!(node_headers.iter().any(|h| h.contains("tx_fixture")));
        assert!(node_headers.iter().any(|h| h.contains("rx_fixture")));

        let meta: Value = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta["schema"], "sipi.channel.touchstone-result.v1");
        assert_eq!(meta["diagnostics"]["touchstone_network"]["acceptance"], false);
        assert_eq!(meta["diagnostics"]["touchstone_network"]["stage_count"], 3);
        assert_eq!(
            meta["diagnostics"]["touchstone_network"]["frequency_grid_coverage"]["has_dc"],
            true
        );
        assert_eq!(
            meta["diagnostics"]["touchstone_network"]["passivity"]["passes_bound"],
            true
        );
        assert_eq!(
            meta["diagnostics"]["touchstone_network"]["reciprocity"]["passes_bound"],
            true
        );
    }

    #[test]
    fn touchstone_network_policy_runs_direct_s2p_file_and_s4p_file() {
        let root = Temp::new();
        let s2p_path = root.0.join("line.s2p");
        let s2p_content = "# GHz S RI R 50\n\
                           0.0  0.0 0.0  1.0 0.0  1.0 0.0  0.0 0.0\n\
                           1.0  0.0 0.0  0.9 -0.1 0.9 -0.1 0.0 0.0\n\
                           2.0  0.0 0.0  0.8 -0.2 0.8 -0.2 0.0 0.0\n";
        fs::write(&s2p_path, s2p_content).unwrap();

        let mut req: Value = serde_json::from_slice(TEMPLATE_TOUCHSTONE).unwrap();
        req["channel"]["value"] = serde_json::json!({
            "filePath": "line.s2p",
            "referenceImpedance": 50.0,
            "sourceImpedance": 50.0,
            "loadImpedance": 50.0,
            "applyRaisedCosineWindow": false
        });

        let output = root.run_touchstone(&serde_json::to_vec(&req).unwrap(), "s2p_run");
        assert!(output.status.success(), "{output:?}");
        let dir = root.0.join("s2p_run");
        assert!(dir.join("receipt.json").is_file());
        assert!(dir.join("frequency-response.csv").is_file());
        let meta: Value = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta["diagnostics"]["touchstone_network"]["stage_count"], 1);

        // Now test 4-port S4P file with differential port mapping
        let s4p_path = root.0.join("diff_channel.s4p");
        let s4p_content = "# GHz S RI R 50\n\
0.0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n\
1.0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n\
2.0 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02 0.05 -0.02\n";
        fs::write(&s4p_path, s4p_content).unwrap();

        req["channel"]["value"] = serde_json::json!({
            "filePath": "diff_channel.s4p",
            "portMap": "tx_plus_rx_plus_tx_minus_rx_minus",
            "referenceImpedance": 50.0,
            "sourceImpedance": 50.0,
            "loadImpedance": 50.0,
            "applyRaisedCosineWindow": false
        });

        let output4 = root.run_touchstone(&serde_json::to_vec(&req).unwrap(), "s4p_run");
        assert!(output4.status.success(), "{output4:?}");
        let dir4 = root.0.join("s4p_run");
        assert!(dir4.join("receipt.json").is_file());
        assert!(dir4.join("frequency-response.csv").is_file());
    }

    #[test]
    fn touchstone_network_runs_with_b4_eq_and_b5_dfe_cdr() {
        let root = Temp::new();
        let mut req: Value = serde_json::from_slice(TEMPLATE_TOUCHSTONE).unwrap();

        // Enable B4 TX FFE (3 taps: precursor, cursor, postcursor)
        req["tx"]["ffe"] = serde_json::json!({
            "enabled": true,
            "weights": [-0.1, 0.8, -0.1],
            "cursorPosition": 1
        });

        // Enable B4 RX CTLE (8 GHz zero, 16 GHz pole, 6 dB boost)
        req["rx"]["nativeCtleEnabled"] = true.into();
        req["rx"]["ctle"] = serde_json::json!({
            "bandwidth": 16e9,
            "peakFrequency": 8e9,
            "peakMagnitudeDb": 6.0,
            "frequencyStepHz": 125e6,
            "frequencyMaxHz": 64e9
        });

        // Enable B4 RX FFE
        req["rx"]["ffe"] = serde_json::json!({
            "enabled": true,
            "weights": [0.0, 1.0, 0.0],
            "cursorPosition": 1
        });

        // Enable B5 DFE and CDR (4 taps, adaptive gain)
        req["rx"]["dfeTaps"] = 4.into();
        req["rx"]["dfe"] = serde_json::json!({
            "gain": 0.1,
            "decisionScaler": 0.5,
            "deltaT": 1e-13,
            "alpha": 0.01,
            "bandwidth": 32e9,
            "ideal": false,
            "useAgc": false,
            "nLockAve": 10,
            "relLockTol": 0.1,
            "lockSustain": 5,
            "nAve": 10,
            "agcNAve": 10
        });

        let output = root.run_touchstone(&serde_json::to_vec(&req).unwrap(), "b4_b5_run");
        assert!(output.status.success(), "{output:?}");
        let dir = root.0.join("b4_b5_run");

        for name in [
            "request.json",
            "meta.json",
            "arrays.npz",
            "waveforms.csv",
            "channel-impulse.csv",
            "frequency-response.csv",
            "cascade-nodes.csv",
            "report.html",
            "channel-report.js",
            "receipt.json",
        ] {
            assert!(dir.join(name).is_file(), "missing artifact: {name}");
        }

        let (headers, rows) = csv(dir.join("waveforms.csv"));
        assert_eq!(headers[0], "time_s");
        assert!(headers.contains(&"tx_waveform_v".to_string()));
        assert!(headers.contains(&"channel_output_v".to_string()));
        assert!(headers.contains(&"rx_input_v".to_string()));
        assert!(headers.contains(&"rx_output_v".to_string()));
        assert_eq!(rows.len(), 8192); // 512 bits * 16 samples/UI

        let receipt: Value = serde_json::from_slice(&fs::read(dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt["status"], "complete");
        assert_eq!(receipt["channel_policy"], "touchstone-network-v1");
        assert_eq!(receipt["acceptance"], false);
    }

    #[test]
    fn touchstone_network_runs_b6_statistical_eye_jitter_and_bathtub_with_full_csvs() {
        let root = Temp::new();
        let mut req: Value = serde_json::from_slice(TEMPLATE_TOUCHSTONE).unwrap();

        // 1024 bits allows 2 full PRBS9 periods for jitter decomposition
        req["timebase"]["nbits"] = 1024.into();
        req["analysis"]["includeJitter"] = true.into();
        req["analysis"]["includeBathtub"] = true.into();
        req["analysis"]["statisticalEye"] = serde_json::json!({
            "targetBer": 1e-12,
            "timePoints": 64,
            "voltageResolution": 1e-3,
            "contourBerLevels": [1e-3, 1e-6, 1e-9, 1e-12],
            "postReceiverOutput": false,
            "maxDistributionStates": 200000
        });

        let output = root.run_touchstone(&serde_json::to_vec(&req).unwrap(), "b6_eye_run");
        assert!(output.status.success(), "{output:?}");
        let dir = root.0.join("b6_eye_run");

        for name in [
            "request.json",
            "meta.json",
            "arrays.npz",
            "waveforms.csv",
            "channel-impulse.csv",
            "frequency-response.csv",
            "cascade-nodes.csv",
            "eye-metrics.csv",
            "bathtub.csv",
            "eye-contours.csv",
            "report.html",
            "channel-report.js",
            "receipt.json",
        ] {
            assert!(dir.join(name).is_file(), "missing artifact: {name}");
        }

        // Verify eye-metrics.csv content
        let eye_text = fs::read_to_string(dir.join("eye-metrics.csv")).unwrap();
        assert!(eye_text.contains("eye_height_v"));
        assert!(eye_text.contains("eye_width_ps"));
        assert!(eye_text.contains("jitter_chnl_isi_s"));
        assert!(eye_text.contains("jitter_chnl_dual_dirac_random_s"));

        // Verify bathtub.csv content
        let (bathtub_headers, bathtub_rows) = csv(dir.join("bathtub.csv"));
        assert_eq!(bathtub_headers, vec!["time_s", "time_ui", "bathtub_ber"]);
        assert!(!bathtub_rows.is_empty());
        assert!(bathtub_rows.iter().all(|r| r.len() == 3));

        // Verify eye-contours.csv content
        let (contour_headers, contour_rows) = csv(dir.join("eye-contours.csv"));
        assert_eq!(contour_headers, vec!["contour_index", "x_ui", "y_v"]);
        assert!(!contour_rows.is_empty());

        // Verify report.html has eye navigation, summary values, and bathtub section
        let html = fs::read_to_string(dir.join("report.html")).unwrap();
        assert!(html.contains("Eye metrics CSV"));
        assert!(html.contains("Bathtub CSV"));
        assert!(html.contains("Eye contours CSV"));
        assert!(html.contains("Eye height"));
        assert!(html.contains("Eye width"));
        assert!(html.contains("data-view=\"bathtub\""));
        assert!(html.contains("BER Bathtub curve"));

        // Verify receipt
        let receipt: Value = serde_json::from_slice(&fs::read(dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt["status"], "complete");
        assert_eq!(receipt["channel_policy"], "touchstone-network-v1");
        assert!(receipt["artifacts"]["eye-metrics.csv"].is_object());
        assert!(receipt["artifacts"]["bathtub.csv"].is_object());
        assert!(receipt["artifacts"]["eye-contours.csv"].is_object());
    }

    #[test]
    fn touchstone_network_runs_b5_training_window_and_exports_adaptation_and_events() {
        let root = Temp::new();
        let mut req: Value = serde_json::from_slice(TEMPLATE_TOUCHSTONE).unwrap();

        // Enable B5 DFE with preloaded state and training window (10 to 200 UI)
        req["rx"]["dfeTaps"] = 4.into();
        req["rx"]["dfe"] = serde_json::json!({
            "gain": 0.05,
            "decisionScaler": 0.5,
            "deltaT": 1e-13,
            "alpha": 0.01,
            "bandwidth": 32e9,
            "ideal": false,
            "useAgc": false,
            "nLockAve": 10,
            "relLockTol": 0.1,
            "lockSustain": 5,
            "nAve": 5,
            "agcNAve": 10,
            "initialWeights": [0.05, -0.02, 0.01, -0.005],
            "initialValues": [1.0, -1.0, 1.0, -1.0],
            "initialCorrections": [0.0, 0.0, 0.0, 0.0],
            "trainingStartUi": 10,
            "trainingEndUi": 200
        });

        let output = root.run_touchstone(&serde_json::to_vec(&req).unwrap(), "b5_training_run");
        assert!(output.status.success(), "{output:?}");
        let dir = root.0.join("b5_training_run");

        assert!(dir.join("dfe-adaptation.csv").is_file());
        assert!(dir.join("dfe-events.csv").is_file());

        // Check dfe-adaptation.csv
        let (adapt_headers, adapt_rows) = csv(dir.join("dfe-adaptation.csv"));
        assert_eq!(
            adapt_headers,
            vec!["clock_index", "time_s", "tap_0_weight", "tap_1_weight", "tap_2_weight", "tap_3_weight"]
        );
        assert!(!adapt_rows.is_empty());

        // Verify strict frozen weight invariance: all clocks >= 200 must match clock 200 exactly!
        if adapt_rows.len() > 200 {
            let frozen_row = &adapt_rows[200];
            for row in &adapt_rows[200..] {
                assert_eq!(row[2], frozen_row[2], "tap 0 drifted after training end!");
                assert_eq!(row[3], frozen_row[3], "tap 1 drifted after training end!");
                assert_eq!(row[4], frozen_row[4], "tap 2 drifted after training end!");
                assert_eq!(row[5], frozen_row[5], "tap 3 drifted after training end!");
            }
        }

        // Check dfe-events.csv
        let (event_headers, event_rows) = csv(dir.join("dfe-events.csv"));
        assert_eq!(
            event_headers,
            vec!["clock_index", "time_s", "slicer_input_v", "decision", "error_v", "update_enabled", "bank_updated"]
        );
        assert_eq!(event_rows.len(), adapt_rows.len().saturating_sub(1));

        // Check meta.json diagnostics for invariance assertion
        let meta: Value = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        let inv = &meta["diagnostics"]["touchstone_network"]["dfe_training_invariance"];
        assert_eq!(inv["checked"], true);
        assert_eq!(inv["training_end_ui"], 200);
        assert_eq!(inv["passes_invariance"], true);
        assert_eq!(inv["maximum_drift"], 0.0);

        // Verify receipt
        let receipt: Value = serde_json::from_slice(&fs::read(dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt["status"], "complete");
        assert!(receipt["artifacts"]["dfe-adaptation.csv"].is_object());
        assert!(receipt["artifacts"]["dfe-events.csv"].is_object());
    }

    #[test]
    fn touchstone_network_runs_pam4_modulation_with_three_eye_metrics() {
        let root = Temp::new();
        let mut req: Value = serde_json::from_slice(TEMPLATE_TOUCHSTONE).unwrap();

        // Configure PAM4 modulation with 512 bits (= 256 symbols)
        req["modulation"] = "pam4".into();
        req["timebase"]["nbits"] = 512.into();

        let output = root.run_touchstone(&serde_json::to_vec(&req).unwrap(), "pam4_run");
        assert!(output.status.success(), "{output:?}");
        let dir = root.0.join("pam4_run");

        for name in [
            "request.json",
            "meta.json",
            "arrays.npz",
            "waveforms.csv",
            "channel-impulse.csv",
            "frequency-response.csv",
            "cascade-nodes.csv",
            "eye-metrics.csv",
            "report.html",
            "channel-report.js",
            "receipt.json",
        ] {
            assert!(dir.join(name).is_file(), "missing artifact: {name}");
        }

        // Verify eye-metrics.csv contains PAM4 four levels, three thresholds, three eyes, and RLM
        let eye_text = fs::read_to_string(dir.join("eye-metrics.csv")).unwrap();
        assert!(eye_text.contains("pam4_level_0_v"));
        assert!(eye_text.contains("pam4_level_1_v"));
        assert!(eye_text.contains("pam4_level_2_v"));
        assert!(eye_text.contains("pam4_level_3_v"));
        assert!(eye_text.contains("pam4_threshold_lower_v"));
        assert!(eye_text.contains("pam4_threshold_mid_v"));
        assert!(eye_text.contains("pam4_threshold_upper_v"));
        assert!(eye_text.contains("pam4_eye_height_lower_v"));
        assert!(eye_text.contains("pam4_eye_height_mid_v"));
        assert!(eye_text.contains("pam4_eye_height_upper_v"));
        assert!(eye_text.contains("pam4_eye_height_worst_v"));
        assert!(eye_text.contains("pam4_eye_width_worst_ps"));
        assert!(eye_text.contains("pam4_rlm"));
        assert!(eye_text.contains("pam4_symbol_count"));

        // Verify meta.json metrics
        let meta: Value = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        let metrics = &meta["backend_metadata"]["metrics"];
        assert_eq!(metrics["pam4_symbol_count"], 256.0);
        let rlm = metrics["pam4_rlm"].as_f64().unwrap();
        assert!(rlm > 0.0 && rlm <= 1.0, "unexpected rlm: {rlm}");
        let worst_eh = metrics["pam4_eye_height_worst_v"].as_f64().unwrap();
        assert!(worst_eh > 0.0, "worst eye height must be positive for low-loss line: {worst_eh}");

        // Verify report.html has PAM4 summary cards
        let html = fs::read_to_string(dir.join("report.html")).unwrap();
        assert!(html.contains("Modulation"));
        assert!(html.contains("PAM4"));
        assert!(html.contains("PAM4 RLM"));
        assert!(html.contains("Worst eye height"));
        assert!(html.contains("Worst eye width"));

        // Verify receipt
        let receipt: Value = serde_json::from_slice(&fs::read(dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt["status"], "complete");
        assert_eq!(receipt["channel_policy"], "touchstone-network-v1");
        assert!(receipt["artifacts"]["eye-metrics.csv"].is_object());
    }

    #[test]
    fn touchstone_network_runs_multi_channel_crosstalk_next_and_fext() {
        let root = Temp::new();
        let mut req: Value = serde_json::from_slice(TEMPLATE_TOUCHSTONE).unwrap();
        req["timebase"]["nbits"] = 256.into();
        // Add two aggressors to the channel specification
        let aggressors = serde_json::json!([
            {
                "name": "fext_agg1",
                "kind": "fext",
                "amplitudeV": 1.0,
                "delaySeconds": 15.0e-12,
                "freqOffsetPpm": 50.0,
                "couplingCoeff": 0.08,
                "prbsOrder": 7,
                "prbsSeed": 111
            },
            {
                "name": "next_agg2",
                "kind": "next",
                "amplitudeV": 0.8,
                "delaySeconds": 0.0,
                "freqOffsetPpm": -30.0,
                "couplingCoeff": 0.05,
                "prbsOrder": 9,
                "prbsSeed": 222
            }
        ]);
        req["channel"]["value"]["aggressors"] = aggressors;

        let output = root.run_touchstone(&serde_json::to_vec(&req).unwrap(), "crosstalk_run");
        assert!(output.status.success(), "{output:?}");
        let dir = root.0.join("crosstalk_run");
        // Verify eye-metrics.csv has crosstalk metrics
        let eye_text = fs::read_to_string(dir.join("eye-metrics.csv")).unwrap();
        assert!(eye_text.contains("crosstalk_rms_v"));
        assert!(eye_text.contains("crosstalk_peak_to_peak_v"));
        assert!(eye_text.contains("crosstalk_scr_db"));
        assert!(eye_text.contains("crosstalk_fext_agg1_rms_v"));
        assert!(eye_text.contains("crosstalk_next_agg2_rms_v"));

        // Verify meta.json metrics
        let meta: Value = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        let metrics = &meta["backend_metadata"]["metrics"];
        assert_eq!(metrics["crosstalk_aggressor_count"], 2.0);
        let rms = metrics["crosstalk_rms_v"].as_f64().unwrap();
        assert!(rms > 0.0, "crosstalk RMS must be strictly positive: {rms}");
        let p2p = metrics["crosstalk_peak_to_peak_v"].as_f64().unwrap();
        assert!(p2p > 0.0, "crosstalk peak-to-peak must be strictly positive: {p2p}");
        let scr = metrics["crosstalk_scr_db"].as_f64().unwrap();
        assert!(scr.is_finite(), "crosstalk SCR must be finite: {scr}");

        // Verify report.html has crosstalk summary cards
        let html = fs::read_to_string(dir.join("report.html")).unwrap();
        assert!(html.contains("Crosstalk RMS"));
        assert!(html.contains("Crosstalk P-P"));
        assert!(html.contains("SCR"));

        // Verify receipt
        let receipt: Value = serde_json::from_slice(&fs::read(dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt["status"], "complete");
        assert_eq!(receipt["channel_policy"], "touchstone-network-v1");
        assert!(receipt["artifacts"]["eye-metrics.csv"].is_object());
    }

    #[test]
    fn touchstone_network_runs_measured_tx_pulse_stimulus() {
        let root = Temp::new();
        let mut req: Value = serde_json::from_slice(TEMPLATE_TOUCHSTONE).unwrap();
        req["timebase"]["nbits"] = 256.into();

        // Empirical single-pulse response measured or fitted from lab data
        let pulse = vec![0.0, 0.05, 0.25, 0.70, 1.0, 0.75, 0.35, 0.10, 0.02, 0.0];
        req["tx"]["measuredPulse"] = serde_json::json!({
            "pulseResponseV": pulse,
            "amplitudeScale": 0.9,
            "referencePlane": "tp0a"
        });

        let output = root.run_touchstone(&serde_json::to_vec(&req).unwrap(), "measured_tx_run");
        assert!(output.status.success(), "{output:?}");
        let dir = root.0.join("measured_tx_run");

        // Verify meta.json records that measured pulse was enabled
        let meta: Value = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        let metrics = &meta["backend_metadata"]["metrics"];
        assert_eq!(metrics["tx_measured_pulse_enabled"], 1.0);

        // Verify waveforms.csv was exported and contains smooth transitions
        let wave_csv = fs::read_to_string(dir.join("waveforms.csv")).unwrap();
        assert!(wave_csv.contains("tx_waveform_v"));
        assert!(wave_csv.contains("rx_output_v"));

        // Verify receipt
        let receipt: Value = serde_json::from_slice(&fs::read(dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt["status"], "complete");
        assert_eq!(receipt["channel_policy"], "touchstone-network-v1");
    }

    #[test]
    fn channel_sweep_runs_and_exports_ranked_csv_and_optimal_metrics() {
        let root = Temp::new();
        let mut req: Value = serde_json::from_slice(TEMPLATE_TOUCHSTONE).unwrap();
        req["timebase"]["nbits"] = 256.into();
        req["sweep"] = serde_json::json!({
            "ctlePeakingGainDb": [0.0, 3.0, 6.0],
            "txFfePrecursor": [-0.1, 0.0],
            "txFfePostcursor": [-0.1, 0.0],
            "rankingMetric": "eye_height_worst_v"
        });

        let req_file = root.0.join("sweep_req.json");
        fs::write(&req_file, serde_json::to_vec_pretty(&req).unwrap()).unwrap();
        let out_dir = root.0.join("sweep_run");

        let output = cli(&[
            "channel",
            "sweep",
            req_file.to_str().unwrap(),
            "--output-dir",
            out_dir.to_str().unwrap(),
            "--channel-policy",
            "touchstone-network-v1",
        ]);
        assert!(output.status.success(), "{output:?}");

        // Verify sweep-results.csv
        let csv_text = fs::read_to_string(out_dir.join("sweep-results.csv")).unwrap();
        assert!(csv_text.contains("rank,candidate_id,ctle_boost_db"));
        assert!(csv_text.contains("valid"));

        // Verify meta.json
        let meta: Value = serde_json::from_slice(&fs::read(out_dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta["schema"], "sipi.channel.sweep-result.v1");
        assert_eq!(meta["totalCandidates"], 12);
        assert_eq!(meta["validCandidates"], 12);
        let opt_eh = meta["optimalEyeHeightV"].as_f64().unwrap();
        assert!(opt_eh > 0.0, "optimal eye height must be strictly positive: {opt_eh}");

        // Verify receipt
        let receipt: Value = serde_json::from_slice(&fs::read(out_dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt["status"], "complete");
        assert_eq!(receipt["command"], "channel sweep");
        assert!(receipt["artifacts"]["sweep-results.csv"].is_object());
    }

    #[test]
    fn ami_help_returns_usage_and_capabilities() {
        let output = cli(&["ami", "help"]);
        assert!(output.status.success(), "{output:?}");
        let res = result(&output);
        assert_eq!(res["schema"], "sipi.ami.help.v1");
        assert_eq!(res["platform"], "windows-x64");
    }

    #[test]
    fn ami_run_executes_mock_model_and_exports_artifacts() {
        let root = Temp::new();
        let mock_source = r#"
#![allow(unsafe_op_in_unsafe_fn)]
use std::ffi::{c_char, c_long, c_void};
static INIT_OUT: &[u8] = b"init-out\0";
static GETWAVE_OUT: &[u8] = b"getwave-out\0";
#[unsafe(no_mangle)]
pub unsafe extern "C" fn AMI_Init(matrix: *mut f64, _rows: c_long, _aggressors: c_long, _dt: f64, _bit: f64, _params: *mut c_char, out: *mut *mut c_char, handle: *mut *mut c_void, _msg: *mut *mut c_char) -> c_long {
    *matrix = 42.0;
    *out = INIT_OUT.as_ptr() as *mut c_char;
    *handle = 1usize as *mut c_void;
    1
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn AMI_GetWave(wave: *mut f64, size: c_long, clocks: *mut f64, out: *mut *mut c_char, _handle: *mut c_void) -> c_long {
    *out = GETWAVE_OUT.as_ptr() as *mut c_char;
    if size > 0 { *wave = 7.0; }
    if size > 1 { *wave.add(1) = 8.0; }
    *clocks = 1e-12;
    *clocks.add(1) = -1.0;
    1
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn AMI_Close(_handle: *mut c_void) -> c_long {
    1
}
"#;
        let src_path = root.0.join("mock_ami.rs");
        fs::write(&src_path, mock_source).unwrap();
        let dll_path = root.0.join("mock_ami.dll");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let status = Command::new(rustc)
            .args(["--crate-type", "cdylib", "--edition", "2024"])
            .arg(&src_path)
            .arg("-o")
            .arg(&dll_path)
            .status()
            .expect("compile mock AMI DLL");
        assert!(status.success());

        let req = serde_json::json!({
            "dllPath": dll_path.to_str().unwrap(),
            "sampleIntervalS": 1.0e-12,
            "bitTimeS": 1.0e-11,
            "impulseMatrix": [0.0, 1.0],
            "rows": 2,
            "aggressors": 0,
            "waveformIn": [0.0, 0.0],
            "clockCapacity": 4,
            "parametersIn": "(mode success)"
        });
        let req_file = root.0.join("ami_req.json");
        fs::write(&req_file, serde_json::to_vec_pretty(&req).unwrap()).unwrap();
        let out_dir = root.0.join("ami_out");

        let output = cli(&[
            "ami",
            "run",
            req_file.to_str().unwrap(),
            "--output-dir",
            out_dir.to_str().unwrap(),
        ]);
        assert!(output.status.success(), "{output:?}");

        // Verify output artifacts
        assert!(out_dir.join("parameters_out.txt").is_file());
        assert_eq!(fs::read_to_string(out_dir.join("parameters_out.txt")).unwrap(), "init-out");

        assert!(out_dir.join("waveform_out.csv").is_file());
        let wave_csv = fs::read_to_string(out_dir.join("waveform_out.csv")).unwrap();
        assert!(wave_csv.contains("7.000000e0"));
        assert!(wave_csv.contains("8.000000e0"));

        assert!(out_dir.join("clocks.csv").is_file());
        let clocks_csv = fs::read_to_string(out_dir.join("clocks.csv")).unwrap();
        assert!(clocks_csv.contains("1.000000e-12"));

        assert!(out_dir.join("meta.json").is_file());
        let meta: Value = serde_json::from_slice(&fs::read(out_dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta["getWaveExecuted"], true);
        assert_eq!(meta["clockCount"], 1);

        assert!(out_dir.join("receipt.json").is_file());
        let receipt: Value = serde_json::from_slice(&fs::read(out_dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt["status"], "complete");
        assert_eq!(receipt["command"], "ami run");
    }

    #[test]
    fn sparameter_benchmark_suite_evaluates_loss_stub_notch_and_mixed_mode() {
        use sipi_channel::{
            FourPortS, calculate_sparameter_metrics, compute_full_mixed_mode_matrix,
            create_analytic_lossy_microstrip, create_analytic_resonant_stub,
        };
        use sipi_types::{Complex64, Hertz, Ohms};
        let freqs: Vec<Hertz> = (0..=200)
            .map(|i| Hertz::try_new(i as f64 * 100.0e6).unwrap())
            .collect();
        let ref_z = Ohms::try_new(50.0).unwrap();

        // 1. Lossy microstrip (10 cm, 50 Ohm, FR4)
        let line = create_analytic_lossy_microstrip(
            &freqs,
            ref_z,
            0.10,
            50.0,
            1.5e8,
            1.0,
            4.0,
            0.02,
        )
        .unwrap();
        let metrics = calculate_sparameter_metrics(&line).unwrap();
        assert!(metrics.passivity.passes_bound);
        assert!(metrics.reciprocity.passes_bound);
        assert!(metrics.max_insertion_loss_db > 5.0);
        assert!(metrics.group_delay_ps[100] > 600.0 && metrics.group_delay_ps[100] < 700.0);

        // 2. Open stub notch filter (2.5 mm -> 15 GHz quarter-wave notch)
        let stub_freqs: Vec<Hertz> = (0..=500)
            .map(|i| Hertz::try_new(i as f64 * 50.0e6).unwrap())
            .collect();
        let stub = create_analytic_resonant_stub(
            &stub_freqs,
            ref_z,
            0.0025,
            50.0,
            1.5e8,
        )
        .unwrap();
        let stub_metrics = calculate_sparameter_metrics(&stub).unwrap();
        assert!(stub_metrics.passivity.passes_bound);
        assert!(!stub_metrics.detected_notches.is_empty());
        let notch = &stub_metrics.detected_notches[0];
        assert!((notch.notch_frequency_hz - 15.0e9).abs() <= 100.0e6);
        assert!(notch.depth_db > 20.0);

        // 3. Mixed-mode differential 4-port matrix
        let zero = Complex64::try_new(0.0, 0.0).unwrap();
        let s21_val = Complex64::try_new(0.85, 0.0).unwrap();
        let mut mat = [[zero; 4]; 4];
        mat[1][0] = s21_val;
        mat[0][1] = s21_val;
        mat[3][2] = s21_val;
        mat[2][3] = s21_val;
        let mm = compute_full_mixed_mode_matrix(FourPortS::new(mat), 0, 2, 1, 3).unwrap();
        assert!((mm.sdd[1][0].real() - 0.85).abs() < 1e-12);
        assert_eq!(mm.scd[1][0].real(), 0.0);
    }

    #[test]
    fn ddr_interface_benchmarks_evaluate_ddr4_and_ddr5_jedec_masks_and_dfe() {
        use sipi_channel::{
            DdrRxMaskSpec, create_ddr4_dq_channel_network, create_ddr5_dq_channel_network,
            evaluate_ddr_rx_mask,
        };
        use sipi_types::{Hertz, Ohms};

        let freqs: Vec<Hertz> = (0..=100)
            .map(|i| Hertz::try_new(i as f64 * 100.0e6).unwrap())
            .collect();
        let ref_z = Ohms::try_new(50.0).unwrap();

        // 1. DDR4-3200 channel network
        let ddr4_net = create_ddr4_dq_channel_network(
            &freqs,
            ref_z,
            0.12,    // 12 cm main trace
            0.015,   // 1.5 cm DIMM stub
            48.0,    // 48 Ohm ODT
            0.8e-12, // 0.8 pF DRAM Cin
        )
        .unwrap();
        assert!(ddr4_net.sample_count() > 0);

        let ddr4_mask = DdrRxMaskSpec::ddr4_3200();
        let spui = 16;
        let dt4 = (ddr4_mask.ui_ps / spui as f64) * 1.0e-12;

        // Generate compliant DDR4-3200 waveform
        let mut ddr4_wave = Vec::new();
        for k in 0..64 {
            let v = if k % 2 == 0 { 0.80 } else { 0.40 };
            dd4_wave_extend(&mut ddr4_wave, v, spui);
        }
        let res4 = evaluate_ddr_rx_mask(&ddr4_wave, spui, dt4, &ddr4_mask);
        assert!(res4.passed);
        assert_eq!(res4.mask_violations, 0);
        assert!(res4.voltage_margin_v > 0.0);
        assert!(res4.timing_margin_ps > 0.0);

        // 2. DDR5-6400 channel network with DFE
        let ddr5_net = create_ddr5_dq_channel_network(
            &freqs,
            ref_z,
            0.08,    // 8 cm trace
            0.008,   // 0.8 cm stub
            40.0,    // 40 Ohm ODT
            0.6e-12, // 0.6 pF DRAM Cin
        )
        .unwrap();
        assert!(ddr5_net.sample_count() > 0);

        let ddr5_mask = DdrRxMaskSpec::ddr5_6400();
        let dt5 = (ddr5_mask.ui_ps / spui as f64) * 1.0e-12;

        // Severe postcursor ISI closes un-equalized DDR5 eye (penetrating the 80 mV mask)
        let mut ddr5_closed = Vec::new();
        for k in 0..64 {
            let v = if k % 2 == 0 { 0.58 } else { 0.52 }; // Severe ISI collapsed within [0.51, 0.59]
            dd4_wave_extend(&mut ddr5_closed, v, spui);
        }
        let res5_closed = evaluate_ddr_rx_mask(&ddr5_closed, spui, dt5, &ddr5_mask);
        assert!(!res5_closed.passed);
        assert!(res5_closed.mask_violations > 0);

        // 4-Tap DFE cancellation opens DDR5 eye
        let mut ddr5_open = Vec::new();
        for k in 0..64 {
            let v = if k % 2 == 0 { 0.72 } else { 0.38 };
            dd4_wave_extend(&mut ddr5_open, v, spui);
        }
        let res5_open = evaluate_ddr_rx_mask(&ddr5_open, spui, dt5, &ddr5_mask);
        assert!(res5_open.passed);
        assert_eq!(res5_open.mask_violations, 0);
        assert!(res5_open.voltage_margin_v > 0.0);
    }

    #[test]
    fn transient_and_pdn_benchmarks_evaluate_tdr_impedance_and_voltage_droop() {
        use sipi_channel::{
            PdnNetworkSpecV1, calculate_pdn_impedance_profile,
            reconstruct_tdr_impedance_profile, simulate_pdn_transient_droop,
        };
        use sipi_types::Hertz;

        // 1. TDR characteristic impedance profile reconstruction
        let dt = 1.0e-12; // 1 ps
        let mut refl = vec![0.0; 50]; // 50 Ohm section (Gamma = 0)
        refl.extend(std::iter::repeat_n(0.20, 50)); // 75 Ohm step (Gamma = +0.20)
        let tdr = reconstruct_tdr_impedance_profile(&refl, dt, 50.0);
        assert_eq!(tdr.time_ps.len(), 100);
        assert_eq!(tdr.z_min_ohms, 50.0);
        assert!((tdr.z_max_ohms - 75.0).abs() < 1e-12);

        // 2. PDN impedance profile and anti-resonance peaks
        let pdn_spec = PdnNetworkSpecV1::standard_core_rail();
        assert!((pdn_spec.target_impedance_ohms() - 0.00425).abs() < 1e-6);

        let freqs: Vec<Hertz> = (1..=100)
            .map(|i| Hertz::try_new(10.0_f64.powf(5.0 + 3.0 * (i as f64 / 100.0))).unwrap())
            .collect();
        let profile = calculate_pdn_impedance_profile(&pdn_spec, &freqs);
        assert_eq!(profile.frequencies_hz.len(), 100);
        assert!(!profile.anti_resonance_peaks.is_empty());

        // 3. Core rail dynamic current step transient
        let tran_res = simulate_pdn_transient_droop(&pdn_spec, 6.0, 1.0, 50.0, 0.1);
        assert_eq!(tran_res.time_ns.len(), 500);
        assert!(tran_res.max_voltage_droop_v > 0.0);
        assert!(tran_res.passed);
        assert!(tran_res.min_rail_voltage_v > pdn_spec.nominal_voltage_v - pdn_spec.nominal_voltage_v * pdn_spec.ripple_tolerance_fraction);
    }

    fn dd4_wave_extend(wave: &mut Vec<f64>, val: f64, count: usize) {
        wave.extend(std::iter::repeat_n(val, count));
    }

    // --- Real AEDT HFSS 3D Layout exports (2026.1) -------------------------
    //
    // These are the fixtures recorded by the field defect report, copied out of
    // `crates/sipi-pybert-direct/tests/fixtures/` into the per-test directory so
    // the request's relative `filePath` resolves. Nothing is re-generated here.

    fn fixture(root: &Temp, name: &str) -> String {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../sipi-pybert-direct/tests/fixtures")
            .join(name);
        let destination = root.0.join(name);
        fs::copy(&source, &destination)
            .unwrap_or_else(|error| panic!("copy fixture {}: {error}", source.display()));
        name.to_owned()
    }

    /// Single-file Touchstone request with the real export's own frequency axis.
    fn touchstone_file_request(file: &str) -> Value {
        let mut request: Value = serde_json::from_slice(TEMPLATE_TOUCHSTONE).unwrap();
        request["timebase"]["nbits"] = 256.into();
        request["channel"]["value"] = serde_json::json!({
            "filePath": file,
            "referenceImpedance": 50.0,
            "sourceImpedance": 50.0,
            "loadImpedance": 50.0,
            "applyRaisedCosineWindow": false,
            "frequencyStepHz": 125e6,
            "frequencyMaxHz": 64e9,
            "impulseLength": 1e-9
        });
        request
    }

    fn meta_at(dir: &std::path::Path) -> Value {
        serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap()
    }

    #[test]
    fn real_hfss_scan_without_dc_is_accepted_and_reports_synthesized_dc() {
        let root = Temp::new();
        let file = fixture(&root, "aedt_hfss_1_64ghz_nodc.s4p");
        let request = touchstone_file_request(&file);
        let output = root.run_touchstone(&serde_json::to_vec(&request).unwrap(), "nodc");
        assert!(output.status.success(), "{output:?}");
        let receipt = result(&output);
        assert_eq!(receipt["status"], "complete");
        assert_eq!(receipt["channel_policy"], "touchstone-network-v1");

        let meta = meta_at(&root.0.join("nodc"));
        let coverage = &meta["diagnostics"]["touchstone_network"]["frequency_grid_coverage"];
        // The simulation grid always starts at 0 Hz, but this export has no
        // measured 0 Hz point: the DC bin is synthesized and must say so.
        assert_eq!(coverage["has_dc"], true);
        assert_eq!(coverage["dc_measured"], false);
        assert_eq!(coverage["dc_synthesized"], true);
        assert_eq!(coverage["dc_source_frequency_hz"], 1.0e9);
        assert_eq!(coverage["dc_method"], "lowest_measured_frequency_held_at_dc");

        let resampling = &meta["diagnostics"]["touchstone_network"]["stages"][0]["resampling"];
        assert_eq!(resampling["measured_min_hz"], 1.0e9);
        assert_eq!(resampling["measured_max_hz"], 64.0e9);
        assert_eq!(resampling["method"], "linear_complex_in_frequency");
        assert!(resampling["held_below_band_points"].as_u64().unwrap() > 0);
        assert!(resampling["max_abs_error_estimate"].is_number());

        // The measured band is used, not extrapolated: the last grid point is
        // the 64 GHz bin and no point lies above the data.
        let (headers, rows) = csv(root.0.join("nodc/frequency-response.csv"));
        assert_eq!(headers[0], "frequency_hz");
        assert_eq!(rows.last().unwrap()[0], 64.0e9);
    }

    #[test]
    fn real_hfss_scan_with_dc_reports_measured_dc() {
        let root = Temp::new();
        let file = fixture(&root, "aedt_hfss_0_64ghz_dc.s4p");
        let request = touchstone_file_request(&file);
        let output = root.run_touchstone(&serde_json::to_vec(&request).unwrap(), "with_dc");
        assert!(output.status.success(), "{output:?}");
        let coverage = &meta_at(&root.0.join("with_dc"))["diagnostics"]["touchstone_network"]
            ["frequency_grid_coverage"];
        assert_eq!(coverage["dc_measured"], true);
        assert_eq!(coverage["dc_synthesized"], false);
        assert_eq!(coverage["dc_source_frequency_hz"], 0.0);
        assert_eq!(coverage["dc_method"], "measured_f=0");
    }

    #[test]
    fn single_point_hfss_export_is_rejected_with_a_locatable_reason() {
        // D1/D1b: a one-point real export cannot define a grid. The failure must
        // name the stage, the file and the two-point requirement instead of the
        // old `cli.stdin-json.v1 / "command failed"` text.
        let root = Temp::new();
        let file = fixture(&root, "aedt_hfss_1pt.s4p");
        let request = touchstone_file_request(&file);
        let output = root.run_touchstone(&serde_json::to_vec(&request).unwrap(), "one_point");
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(!root.0.join("one_point/receipt.json").exists());
        let diagnostic = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(diagnostic.contains("\"code\":\"invalid_input\""), "{diagnostic}");
        assert!(diagnostic.contains("aedt_hfss_1pt.s4p"), "{diagnostic}");
        assert!(diagnostic.contains("at least two measured frequency points"), "{diagnostic}");
        assert!(!diagnostic.contains("\"message\":\"command failed\""), "{diagnostic}");
        // The diagnostic stays path-independent: no absolute temp path leaks.
        assert!(!diagnostic.contains(&root.0.to_string_lossy().to_string()), "{diagnostic}");
    }

    #[test]
    fn uniform_and_nonuniform_touchstone_grids_produce_different_impulse_responses() {
        // D2: the two fixtures carry identical S data at 0/0.1/0.2/0.3 GHz and
        // 0/0.1/0.5/1.0 GHz. Index-order alignment used to produce a
        // bit-identical impulse response for both, i.e. the frequency labels
        // were ignored.
        let root = Temp::new();
        let mut responses = Vec::new();
        for (name, fixture_name) in [
            ("uniform", "uniform_0_01_02_03.s4p"),
            ("nonuniform", "nonuniform_0_01_05_10.s4p"),
        ] {
            let file = fixture(&root, fixture_name);
            let request = touchstone_file_request(&file);
            let output = root.run_touchstone(&serde_json::to_vec(&request).unwrap(), name);
            assert!(output.status.success(), "{name}: {output:?}");
            let dir = root.0.join(name);
            let impulse = fs::read(dir.join("channel-impulse.csv")).unwrap();
            let (_, rows) = csv(dir.join("frequency-response.csv"));
            let resampling =
                meta_at(&dir)["diagnostics"]["touchstone_network"]["stages"][0]["resampling"].clone();
            responses.push((
                format!("{:x}", Sha256::digest(&impulse)),
                rows.last().unwrap()[0],
                resampling,
            ));
        }
        let (uniform_sha, uniform_last_hz, uniform_resampling) = &responses[0];
        let (nonuniform_sha, nonuniform_last_hz, nonuniform_resampling) = &responses[1];
        assert_ne!(uniform_sha, nonuniform_sha, "impulse response ignored the frequency axis");
        // Grid truncated to the narrowest measured band of each file.
        assert_eq!(*uniform_last_hz, 250.0e6);
        assert_eq!(*nonuniform_last_hz, 1.0e9);
        assert_eq!(uniform_resampling["method"], "linear_complex_in_frequency");
        assert_eq!(uniform_resampling["measured_points"], 4);
        assert_eq!(nonuniform_resampling["measured_points"], 4);
        // The sparse 0/0.1/0.5/1.0 GHz file spans a 4-bin gap; the uniform one
        // spans 0.8 bins. Same S data, different real frequency spacing.
        assert_eq!(uniform_resampling["max_measured_gap_bins"], 0.8);
        assert_eq!(nonuniform_resampling["max_measured_gap_bins"], 4.0);
        assert!(uniform_resampling["max_abs_error_estimate"].is_number());
        assert!(nonuniform_resampling["max_abs_error_estimate"].is_number());
    }

    #[test]
    fn unknown_port_map_is_rejected_and_the_effective_map_is_recorded() {
        // D3: an unknown value used to fall back to the default map silently.
        let root = Temp::new();
        let file = fixture(&root, "aedt_hfss_0_64ghz_dc.s4p");

        let mut misspelled = touchstone_file_request(&file);
        misspelled["channel"]["value"]["portMap"] = "typo_xyz".into();
        let output = root.run_touchstone(&serde_json::to_vec(&misspelled).unwrap(), "bad_map");
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(!root.0.join("bad_map/receipt.json").exists());
        let diagnostic = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(diagnostic.contains("unknown portMap 'typo_xyz'"), "{diagnostic}");
        for accepted in [
            "tx_plus_rx_plus_tx_minus_rx_minus",
            "tx_plus_tx_minus_rx_plus_rx_minus",
            "custom:P1,P2,P3,P4",
        ] {
            assert!(diagnostic.contains(accepted), "missing {accepted}: {diagnostic}");
        }

        // `custom:` is the string form of PortMapV1::Custom and is accepted.
        let mut custom = touchstone_file_request(&file);
        custom["channel"]["value"]["portMap"] = "custom:1,3,2,4".into();
        let output = root.run_touchstone(&serde_json::to_vec(&custom).unwrap(), "custom_map");
        assert!(output.status.success(), "{output:?}");
        let port_map =
            meta_at(&root.0.join("custom_map"))["diagnostics"]["touchstone_network"]["stages"][0]
                ["port_map"]
                .clone();
        assert_eq!(port_map["requested"], "custom:1,3,2,4");
        assert_eq!(port_map["effective"], "custom:1,3,2,4");
        assert_eq!(port_map["indices_1_based"]["tx_plus"], 1);
        assert_eq!(port_map["indices_1_based"]["tx_minus"], 3);
        assert_eq!(port_map["indices_1_based"]["rx_plus"], 2);
        assert_eq!(port_map["indices_1_based"]["rx_minus"], 4);

        // Omitting portMap records the effective default instead of hiding it.
        let default_request = touchstone_file_request(&file);
        let output = root.run_touchstone(&serde_json::to_vec(&default_request).unwrap(), "default_map");
        assert!(output.status.success(), "{output:?}");
        let port_map =
            meta_at(&root.0.join("default_map"))["diagnostics"]["touchstone_network"]["stages"][0]
                ["port_map"]
                .clone();
        assert!(port_map["requested"].is_null());
        assert_eq!(port_map["effective"], "tx_plus_rx_plus_tx_minus_rx_minus");
    }

    #[test]
    fn sweep_reports_unmeasured_columns_instead_of_zero_and_honors_the_policy() {
        // D5: the sweep never enables analysis.statisticalEye, so eye_width_ps
        // is unmeasured for NRZ and rlm only exists for PAM4. Both used to be
        // written as 0.00 / empty while meta.json claimed an optimal 0.0.
        let root = Temp::new();
        let file = fixture(&root, "aedt_hfss_0_64ghz_dc.s4p");
        let mut request = touchstone_file_request(&file);
        request["sweep"] = serde_json::json!({
            "ctlePeakingGainDb": [0.0, 3.0],
            "txFfePrecursor": [-0.1],
            "txFfePostcursor": [-0.1],
            "rankingMetric": "eye_height_worst_v"
        });
        let request_file = root.0.join("sweep_request.json");
        fs::write(&request_file, serde_json::to_vec_pretty(&request).unwrap()).unwrap();
        let out_dir = root.0.join("sweep_out");
        let output = cli(&[
            "channel",
            "sweep",
            request_file.to_str().unwrap(),
            "--output-dir",
            out_dir.to_str().unwrap(),
            "--channel-policy",
            "touchstone-network-v1",
        ]);
        assert!(output.status.success(), "{output:?}");
        let csv_text = fs::read_to_string(out_dir.join("sweep-results.csv")).unwrap();
        let header = csv_text.lines().next().unwrap();
        let eye_width_column = header.split(',').position(|name| name == "eye_width_ps").unwrap();
        let rlm_column = header.split(',').position(|name| name == "rlm").unwrap();
        let data_rows = csv_text.lines().skip(1).collect::<Vec<_>>();
        assert_eq!(data_rows.len(), 2);
        for row in &data_rows {
            let fields = row.split(',').collect::<Vec<_>>();
            assert_eq!(fields[eye_width_column], "not_measured", "{row}");
            assert_eq!(fields[rlm_column], "not_measured", "{row}");
            assert_ne!(fields[eye_width_column], "0.00");
        }
        let meta = meta_at(&out_dir);
        assert_eq!(meta["optimalEyeWidthPs"], "not_measured");
        assert_eq!(meta["eyeWidthMeasuredCandidates"], 0);
        assert_eq!(meta["rlmMeasuredCandidates"], 0);
        assert_eq!(meta["rankingMetric"], "eye_height_worst_v");
        assert!(meta["unmeasuredMetricPolicy"].is_string());
        // Ranking still uses the measured eye height, which is positive.
        assert!(meta["optimalEyeHeightV"].as_f64().unwrap() > 0.0);

        // `--channel-policy touchstone-network-v1` is no longer ignored: a
        // metallic-line request under that policy is rejected, not re-routed.
        let mut metallic = input();
        metallic["timebase"]["nbits"] = 64.into();
        metallic["sweep"] = request["sweep"].clone();
        let metallic_file = root.0.join("metallic_sweep.json");
        fs::write(&metallic_file, serde_json::to_vec(&metallic).unwrap()).unwrap();
        let output = cli(&[
            "channel",
            "sweep",
            metallic_file.to_str().unwrap(),
            "--output-dir",
            root.0.join("metallic_sweep_out").to_str().unwrap(),
            "--channel-policy",
            "touchstone-network-v1",
        ]);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("--channel-policy touchstone-network-v1 requires a touchstone channel"));

        // RLM is only measured for PAM4; asking to rank NRZ by it must fail
        // loudly instead of ranking a column that is always empty.
        let mut rlm_request = request.clone();
        rlm_request["sweep"]["rankingMetric"] = "rlm".into();
        let rlm_file = root.0.join("rlm_sweep.json");
        fs::write(&rlm_file, serde_json::to_vec(&rlm_request).unwrap()).unwrap();
        let output = cli(&[
            "channel",
            "sweep",
            rlm_file.to_str().unwrap(),
            "--output-dir",
            root.0.join("rlm_sweep_out").to_str().unwrap(),
            "--channel-policy",
            "touchstone-network-v1",
        ]);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("rankingMetric 'rlm' requires PAM-4 modulation"));
    }

    #[test]
    fn jitter_on_a_short_pattern_names_the_required_bit_count() {
        // D6: 512 bits is one PRBS9 period; DDJ decomposition needs two.
        let root = Temp::new();
        let file = fixture(&root, "aedt_hfss_0_64ghz_dc.s4p");
        let mut request = touchstone_file_request(&file);
        // The shipped PRBS9 template is 512 bits: exactly one pattern period.
        request["timebase"]["nbits"] = 512.into();
        request["analysis"]["includeJitter"] = true.into();
        let output = root.run_touchstone(&serde_json::to_vec(&request).unwrap(), "short_jitter");
        assert_eq!(output.status.code(), Some(5), "{output:?}");
        let diagnostic = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(diagnostic.contains("at least two full PRBS periods"), "{diagnostic}");
        assert!(diagnostic.contains("1022 UI"), "{diagnostic}");
        assert!(diagnostic.contains("512 UI"), "{diagnostic}");
        assert!(diagnostic.contains("timebase.nbits"), "{diagnostic}");

        // `channel help` advertises the requirement up front.
        let help = cli(&["channel", "help"]);
        assert!(help.status.success(), "{help:?}");
        let requirements = &result(&help)["analysis_requirements"]["includeJitter"];
        assert!(requirements.as_str().unwrap().contains("1022"), "{requirements}");
    }

    #[test]
    fn argv_help_routes_accept_a_trailing_json_flag() {
        // D7: callers habitually append `--json`; the argv routes already answer
        // with the JSON envelope, so a single trailing flag must be stripped.
        let channel = cli(&["channel", "help", "--json"]);
        assert!(channel.status.success(), "{channel:?}");
        assert_eq!(result(&channel)["schema"], "sipi.channel.native-help.v1");
        let ami = cli(&["ami", "help", "--json"]);
        assert!(ami.status.success(), "{ami:?}");
        assert_eq!(result(&ami)["schema"], "sipi.ami.help.v1");
        // Only a trailing flag is stripped: extra arguments still fail closed.
        assert_eq!(cli(&["channel", "help", "extra", "--json"]).status.code(), Some(64));
        assert_eq!(cli(&["channel", "help", "--json", "extra"]).status.code(), Some(64));
    }
}
