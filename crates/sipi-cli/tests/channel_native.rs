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

        let dll_sha256 = format!("{:x}", sha2::Sha256::digest(fs::read(&dll_path).unwrap()));
        let req = serde_json::json!({
            "dllPath": dll_path.to_str().unwrap(),
            "dllSha256": dll_sha256,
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
        assert_eq!(meta["dllHashVerified"], true);
        assert_eq!(meta["executionIsolation"], "subprocess");

        assert!(out_dir.join("receipt.json").is_file());
        let receipt: Value = serde_json::from_slice(&fs::read(out_dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt["status"], "complete");
        assert_eq!(receipt["command"], "ami run");
        assert_eq!(receipt["dllHashVerified"], true);
        assert_eq!(receipt["executionIsolation"], "subprocess");

        // Omitting dllSha256 without explicit allowUnverifiedDll must fail closed (exit 2)
        let unverified_req = serde_json::json!({
            "dllPath": dll_path.to_str().unwrap(),
            "sampleIntervalS": 1.0e-12,
            "bitTimeS": 1.0e-11,
            "impulseMatrix": [0.0, 1.0],
            "rows": 2,
            "aggressors": 0
        });
        let unverified_req_file = root.0.join("ami_unverified_req.json");
        fs::write(&unverified_req_file, serde_json::to_vec_pretty(&unverified_req).unwrap()).unwrap();
        let unverified_out = root.0.join("ami_out_unverified");
        let rejected = cli(&[
            "ami",
            "run",
            unverified_req_file.to_str().unwrap(),
            "--output-dir",
            unverified_out.to_str().unwrap(),
        ]);
        assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
        let rejected_json: Value = serde_json::from_slice(&rejected.stdout).unwrap();
        assert_eq!(rejected_json["status"], "invalid");
        assert_eq!(rejected_json["diagnostic_count"], 1);
        let rejected_diag: Value = serde_json::from_slice(&rejected.stderr).unwrap();
        assert_eq!(rejected_diag["code"], "invalid_input");
    }

    #[test]
    fn ami_run_isolates_crashing_vendor_dll_in_subprocess() {
        let root = Temp::new();
        let crash_source = r#"
#![allow(unsafe_op_in_unsafe_fn)]
use std::ffi::{c_char, c_long, c_void};
#[unsafe(no_mangle)]
pub unsafe extern "C" fn AMI_Init(_matrix: *mut f64, _rows: c_long, _aggressors: c_long, _dt: f64, _bit: f64, _params: *mut c_char, _out: *mut *mut c_char, _handle: *mut *mut c_void, _msg: *mut *mut c_char) -> c_long {
    std::process::abort();
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn AMI_Close(_handle: *mut c_void) -> c_long { 1 }
"#;
        let src_path = root.0.join("crash_ami.rs");
        fs::write(&src_path, crash_source).unwrap();
        let dll_path = root.0.join("crash_ami.dll");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let status = Command::new(rustc)
            .args(["--crate-type", "cdylib", "--edition", "2024"])
            .arg(&src_path)
            .arg("-o")
            .arg(&dll_path)
            .status()
            .expect("compile crashing mock AMI DLL");
        assert!(status.success());

        let dll_sha256 = format!("{:x}", sha2::Sha256::digest(fs::read(&dll_path).unwrap()));
        let req = serde_json::json!({
            "dllPath": dll_path.to_str().unwrap(),
            "dllSha256": dll_sha256,
            "sampleIntervalS": 1.0e-12,
            "bitTimeS": 1.0e-11,
            "impulseMatrix": [0.0, 1.0],
            "rows": 2,
            "aggressors": 0
        });
        let req_file = root.0.join("crash_req.json");
        fs::write(&req_file, serde_json::to_vec_pretty(&req).unwrap()).unwrap();
        let out_dir = root.0.join("crash_out");

        let output = cli(&[
            "ami",
            "run",
            req_file.to_str().unwrap(),
            "--output-dir",
            out_dir.to_str().unwrap(),
        ]);
        // Parent `sipi` must survive the child DLL abort and report structured exit code 3
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(body["status"], "invalid");
        assert_eq!(body["diagnostic_count"], 1);
        assert!(!output.stderr.is_empty());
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

    #[test]
    fn idem_state_space_policy_eliminates_gibbs_overshoot_and_exports_artifacts() {
        let root = Temp::new();
        let req_path = root.0.join("idem_req.json");
        let init = cli(&[
            "channel",
            "init",
            req_path.to_str().unwrap(),
            "--template",
            "touchstone-network",
        ]);
        assert!(init.status.success(), "{init:?}");

        let out_dir = root.0.join("idem_out");
        let sim = cli(&[
            "channel",
            "simulate",
            req_path.to_str().unwrap(),
            "--output-dir",
            out_dir.to_str().unwrap(),
            "--channel-policy",
            "idem-state-space-v1",
        ]);
        assert!(sim.status.success(), "{sim:?}");

        let receipt = result(&sim);
        assert_eq!(receipt["channel_policy"], "idem-state-space-v1");
        assert!(receipt["artifacts"]["frequency-response.csv"].is_object());
        assert!(receipt["artifacts"]["waveforms.csv"].is_object());
        assert!(receipt["artifacts"]["channel-impulse.csv"].is_object());

        let meta: Value =
            serde_json::from_slice(&fs::read(out_dir.join("meta.json")).unwrap()).unwrap();
        let tn = &meta["diagnostics"]["touchstone_network"];
        assert_eq!(tn["policy"], "idem-state-space-v1");
        assert_eq!(tn["causality"]["status"], "CausalDelayVfStateSpaceFoh");
        let idem = &tn["idem_delay_vf"];
        assert_eq!(idem["all_poles_strictly_stable"], true);
        assert!(idem["max_passivity_gain"].as_f64().unwrap() <= 1.0 + 1.0e-6);

        // Live ADS 2027 50 Gb/s golden comparison when fixture exists on disk:
        // verifies brick-wall IFFT Gibbs overshoot (1.145x) is eliminated (<1.01x).
        let ads_s2p = std::path::Path::new(
            "C:/Users/z3312/AppData/Local/Temp/sipi_fixtures/golden/ads2027_rlgc_0_40ghz_dc.s2p",
        );
        if ads_s2p.is_file() {
            let mut req_val: Value =
                serde_json::from_slice(&fs::read(&req_path).unwrap()).unwrap();
            req_val["timebase"]["sampleInterval"] = serde_json::json!(1.25e-12);
            req_val["timebase"]["samplesPerUi"] = serde_json::json!(16);
            req_val["timebase"]["dataRate"] = serde_json::json!(50.0e9);
            req_val["timebase"]["nbits"] = serde_json::json!(1024);
            req_val["pattern"] = serde_json::json!({
                "kind": "prbs",
                "order": 7,
                "seed": 17
            });
            req_val["tx"]["amplitude"] = serde_json::json!(0.4);
            req_val["channel"] = serde_json::json!({
                "kind": "touchstone",
                "value": {
                    "filePath": ads_s2p.to_str().unwrap(),
                    "referenceImpedance": 50.0,
                    "sourceImpedance": 50.0,
                    "loadImpedance": 50.0,
                    "frequencyStepHz": 50.0e6,
                    "frequencyMaxHz": 40.0e9
                }
            });
            let ads_req = root.0.join("ads_50g_idem.json");
            fs::write(&ads_req, serde_json::to_vec_pretty(&req_val).unwrap()).unwrap();

            let ads_idem_out = root.0.join("ads_50g_idem_out");
            let ads_sim = cli(&[
                "channel",
                "simulate",
                ads_req.to_str().unwrap(),
                "--output-dir",
                ads_idem_out.to_str().unwrap(),
                "--channel-policy",
                "idem-state-space-v1",
            ]);
            assert!(ads_sim.status.success(), "{ads_sim:?}");

            // Measure settled peak overshoot ratio directly from waveforms.csv
            let wave_csv = fs::read_to_string(ads_idem_out.join("waveforms.csv")).unwrap();
            let mut max_abs_settled = 0.0_f64;
            for line in wave_csv.lines().skip(1) {
                let cols: Vec<&str> = line.split(',').collect();
                if cols.len() >= 3 {
                    let t: f64 = cols[0].parse().unwrap();
                    let ch_out: f64 = cols[2].parse().unwrap();
                    if t >= 2.0e-9 {
                        max_abs_settled = max_abs_settled.max(ch_out.abs());
                    }
                }
            }
            let overshoot_ratio = max_abs_settled / 0.4;
            eprintln!(
                "[CLI ADS 2027 50Gbps IdEM] settled_peak={max_abs_settled:.6} V, overshoot_ratio={overshoot_ratio:.4}x (vs IFFT 1.145x, ADS 0.951x)"
            );
            assert!(
                overshoot_ratio < 1.01,
                "IdEM state-space policy must eliminate brick-wall Gibbs overshoot, got {overshoot_ratio:.4}x"
            );
        }
    }

    #[test]
    fn idem_state_space_policy_covers_metallic_line_physical_matrix() {
        let root = Temp::new();
        let base_template: Value =
            serde_json::from_slice(include_bytes!("../../../examples/channel-native/metallic-line.json"))
                .unwrap();

        let cases: &[(&str, Value)] = &[
            (
                "matched_legacy",
                serde_json::json!({
                    "skinEffectResistanceOhmPerM": 0.0,
                    "dcResistanceOhmPerM": 0.0,
                    "lossTangent": 0.0,
                    "sourceCapacitanceF": 0.0,
                    "loadCapacitanceF": 0.0,
                    "propagationVelocityMPerS": 200.0e6,
                    "applyRaisedCosineWindow": false
                }),
            ),
            (
                "mismatched_legacy",
                serde_json::json!({
                    "skinEffectResistanceOhmPerM": 0.0,
                    "dcResistanceOhmPerM": 0.0,
                    "lossTangent": 0.0,
                    "characteristicImpedance": 85.0,
                    "sourceImpedance": 35.0,
                    "loadImpedance": 90.0,
                    "sourceCapacitanceF": 0.0,
                    "loadCapacitanceF": 0.0,
                    "propagationVelocityMPerS": 200.0e6,
                    "applyRaisedCosineWindow": false
                }),
            ),
            (
                "both_cap",
                serde_json::json!({
                    "skinEffectResistanceOhmPerM": 0.0,
                    "dcResistanceOhmPerM": 0.0,
                    "lossTangent": 0.0,
                    "sourceCapacitanceF": 0.2e-12,
                    "loadCapacitanceF": 0.2e-12,
                    "propagationVelocityMPerS": 200.0e6,
                    "applyRaisedCosineWindow": false
                }),
            ),
            (
                "lossy_metallic",
                serde_json::json!({
                    "skinEffectResistanceOhmPerM": 1.452,
                    "dcResistanceOhmPerM": 0.1876,
                    "lossTangent": 0.02,
                    "sourceCapacitanceF": 0.2e-12,
                    "loadCapacitanceF": 0.2e-12,
                    "propagationVelocityMPerS": 201.0e6,
                    "applyRaisedCosineWindow": true
                }),
            ),
        ];

        for (name, overrides) in cases {
            let mut req = base_template.clone();
            req["runId"] = serde_json::json!(format!("idem-matrix-{name}"));
            req["timebase"]["nbits"] = serde_json::json!(64);
            req["pattern"] = serde_json::json!({
                "kind": "explicit_bits",
                "bit_count": 64,
                "bits": [
                    0,0,0,0,0,0,0,0, 1,1,1,1,1,1,1,1,
                    0,1,0,1,0,1,0,1, 0,1,0,1,0,1,0,1,
                    1,1,1,1,1,1,1,1, 1,1,1,1,1,1,1,1,
                    0,0,0,0,0,0,0,0, 0,0,0,0,0,0,0,0
                ]
            });
            let ch = req["channel"]["value"].as_object_mut().unwrap();
            for (k, v) in overrides.as_object().unwrap() {
                ch.insert(k.clone(), v.clone());
            }

            let req_path = root.0.join(format!("req_{name}.json"));
            let out_dir = root.0.join(format!("out_{name}"));
            fs::write(&req_path, serde_json::to_vec_pretty(&req).unwrap()).unwrap();
            let sim = cli(&[
                "channel",
                "simulate",
                req_path.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--channel-policy",
                "idem-state-space-v1",
            ]);
            assert!(sim.status.success(), "case {name} failed: {sim:?}");

            let meta: Value =
                serde_json::from_slice(&fs::read(out_dir.join("meta.json")).unwrap()).unwrap();
            let pc = &meta["diagnostics"]["physical_channel"];
            assert_eq!(pc["policy"], "idem-state-space-v1");
            let idem = &pc["idem_delay_vf"];
            assert_eq!(idem["all_poles_strictly_stable"], true);
            assert!(
                idem["max_passivity_gain"].as_f64().unwrap() <= 1.0 + 1.0e-6,
                "case {name} violated thermodynamic passivity: {}",
                idem["max_passivity_gain"]
            );
            let dc_gain = idem["dc_gain"].as_f64().unwrap();
            let expected_dc = if *name == "mismatched_legacy" {
                2.0 * 90.0 / (35.0 + 90.0)
            } else if *name == "lossy_metallic" {
                2.0 * 100.0 / (100.0 + 0.1876 * 0.05 + 100.0)
            } else {
                1.0
            };
            assert!(
                (dc_gain - expected_dc).abs() < 1.0e-2,
                "case {name} DC gain mismatch: got {dc_gain}, expected {expected_dc}"
            );
        }
    }

    #[test]
    fn idem_state_space_policy_runs_non_dc_nonuniform_s4p_pam4_long_delay_with_eq_and_eye() {
        let root = Temp::new();

        // Build a physically causal 4-port differential Touchstone (.s4p) on a
        // NON-UNIFORM frequency grid starting at 100 MHz (NO DC!) up to 40 GHz,
        // with 1.50 ns propagation delay (= 2400 samples at dt=0.625 ps, exceeding
        // the old 2048-sample PAM4 lock ceiling).
        let tau_s = 1.50e-9_f64;
        let mut freqs_ghz = Vec::new();
        // Dense low band: 0.10..2.00 GHz (step 0.10 GHz)
        for i in 1..=20 {
            freqs_ghz.push(i as f64 * 0.10);
        }
        // Medium band: 2.25..10.00 GHz (step 0.25 GHz)
        for i in 9..=40 {
            freqs_ghz.push(i as f64 * 0.25);
        }
        // High band: 10.50..40.00 GHz (step 0.50 GHz)
        for i in 21..=80 {
            freqs_ghz.push(i as f64 * 0.50);
        }

        let mut s4p = String::from("! Causal non-DC non-uniform 4-port differential channel\n# GHz S RI R 50\n");
        let f_ref = 10.0e9_f64;
        for &f_ghz in &freqs_ghz {
            let f_hz = f_ghz * 1.0e9;
            let omega = 2.0 * std::f64::consts::PI * f_hz;
            // Causal skin-effect propagation: exp(-alpha*(1+j)*sqrt(f/f_ref) - j*omega*tau)
            let alpha_s = 0.22 * (f_hz / f_ref).sqrt();
            let decay = (-alpha_s).exp();
            let phase = -(omega * tau_s + alpha_s);
            let s21_re = decay * phase.cos();
            let s21_im = decay * phase.sin();
            // Uncoupled differential pair (standard port map: 1->2, 3->4)
            s4p.push_str(&format!(
                "{f_ghz:.6} 0.0 0.0 {s21_re:.10} {s21_im:.10} 0.0 0.0 0.0 0.0\n\
                 {s21_re:.10} {s21_im:.10} 0.0 0.0 0.0 0.0 0.0 0.0\n\
                 0.0 0.0 0.0 0.0 0.0 0.0 {s21_re:.10} {s21_im:.10}\n\
                 0.0 0.0 0.0 0.0 {s21_re:.10} {s21_im:.10} 0.0 0.0\n"
            ));
        }
        let s4p_path = root.0.join("causal_nodc_nonuniform_1p5ns.s4p");
        fs::write(&s4p_path, &s4p).unwrap();

        let req_path = root.0.join("gate2_pam4_s4p.json");
        let req = serde_json::json!({
            "schema": "pybert.simulation.v1",
            "runId": "gate2-nodc-nonuniform-s4p-pam4",
            "modulation": "pam4",
            "pattern": {"kind": "prbs", "order": 9, "seed": 17},
            "timebase": {
                "sampleInterval": 0.625e-12,
                "samplesPerUi": 32,
                "dataRate": 50.0e9,
                "nbits": 1024
            },
            "channel": {
                "kind": "touchstone",
                "value": {
                    "filePath": s4p_path.to_str().unwrap(),
                    "portMap": "standard",
                    "referenceImpedance": 50.0,
                    "sourceImpedance": 50.0,
                    "sourceCapacitanceF": 0.0,
                    "loadImpedance": 50.0,
                    "loadCapacitanceF": 0.05e-12,
                    "applyRaisedCosineWindow": false
                }
            },
            "tx": {
                "amplitude": 0.6,
                "ffe": {"enabled": true, "weights": [-0.05, 0.90, -0.05], "cursorPosition": 1},
                "additiveNoise": null,
                "periodicNoise": null
            },
            "rx": {
                "nativeCtleEnabled": true,
                "ctle": {
                    "bandwidth": 25.0e9,
                    "peakFrequency": 12.5e9,
                    "peakMagnitudeDb": 3.0
                },
                "ffe": {"enabled": true, "weights": [0.0, 1.0, 0.0], "cursorPosition": 1},
                "dfeTaps": 2,
                "dfe": {
                    "gain": 0.05,
                    "decisionScaler": 0.4,
                    "deltaT": 1.0e-13,
                    "alpha": 0.01,
                    "bandwidth": 25.0e9,
                    "ideal": false,
                    "useAgc": false,
                    "nLockAve": 10,
                    "relLockTol": 0.1,
                    "lockSustain": 5,
                    "nAve": 10,
                    "agcNAve": 10
                },
                "viterbiEnabled": false,
                "viterbi": null
            },
            "analysis": {
                "statisticalEye": null,
                "includeJitter": false,
                "includeBathtub": false,
                "berEyeBits": null,
                "jitterEyeUis": null,
                "jitterRelThresh": null
            },
            "limits": {
                "maxTotalSamples": 262144,
                "maxMemoryBytes": 268435456,
                "maxDistributionStates": 200000
            },
            "externalModels": [],
            "legacyOptions": {}
        });
        fs::write(&req_path, serde_json::to_vec_pretty(&req).unwrap()).unwrap();

        let out_dir = root.0.join("gate2_pam4_out");
        let sim = cli(&[
            "channel",
            "simulate",
            req_path.to_str().unwrap(),
            "--output-dir",
            out_dir.to_str().unwrap(),
            "--channel-policy",
            "idem-state-space-v1",
        ]);
        assert!(sim.status.success(), "{sim:?}");

        let meta: Value =
            serde_json::from_slice(&fs::read(out_dir.join("meta.json")).unwrap()).unwrap();
        let tn = &meta["diagnostics"]["touchstone_network"];
        assert_eq!(tn["policy"], "idem-state-space-v1");
        // Verify raw non-DC, non-uniform grid was preserved with zero Cartesian resampling
        assert_eq!(tn["frequency_grid_coverage"]["has_dc"], false);
        assert_eq!(tn["frequency_grid_coverage"]["is_uniform"], false);

        let idem = &tn["idem_delay_vf"];
        assert_eq!(idem["all_poles_strictly_stable"], true);
        assert!(idem["max_passivity_gain"].as_f64().unwrap() <= 1.0 + 1.0e-6);
        let tau_fit = idem["extracted_delay_s"].as_f64().unwrap();
        assert!(
            (tau_fit - tau_s).abs() < 0.05e-9,
            "expected ~1.50 ns extracted delay, got {:.3} ns",
            tau_fit * 1.0e9
        );
        assert!(
            idem["rms_error"].as_f64().unwrap() < 5.0e-3,
            "IdEM fit rms_error too high on non-DC non-uniform S4P: {}",
            idem["rms_error"]
        );

        // Verify PAM4 eye locked cleanly across 2400-sample (>2048) delay with valid IEEE RLM
        let metrics = &meta["backend_metadata"]["metrics"];
        let rlm = metrics["pam4_rlm"].as_f64().unwrap();
        let worst_eh = metrics["pam4_eye_height_worst_v"].as_f64().unwrap();
        eprintln!(
            "[Gate 2 Non-DC Non-Uniform S4P PAM4] tau={:.3} ns, rms={:.3e}, dc_extrap={:.4}, RLM={:.4}, worst_eh={:.4} V",
            tau_fit * 1.0e9,
            idem["rms_error"].as_f64().unwrap(),
            idem["dc_gain"].as_f64().unwrap(),
            rlm,
            worst_eh
        );
        assert!(rlm > 0.85 && rlm <= 1.0, "unexpected PAM4 RLM: {rlm}");
        assert!(worst_eh > 0.05, "expected open PAM4 eye after EQ, got {worst_eh}");
        assert!(out_dir.join("eye-metrics.csv").is_file());
        assert!(out_dir.join("receipt.json").is_file());

        // Also verify `channel sweep --channel-policy idem-state-space-v1` runs
        // directly on the same non-DC, non-uniform S4P file for PAM4 EQ ranking.
        let mut sweep_req = req.clone();
        sweep_req["timebase"]["nbits"] = serde_json::json!(512);
        sweep_req["rx"]["dfeTaps"] = serde_json::json!(0);
        sweep_req["rx"]["dfe"] = Value::Null;
        sweep_req["sweep"] = serde_json::json!({
            "ctlePeakingGainDb": [0.0, 3.0],
            "txFfePrecursor": [-0.05, 0.0],
            "txFfePostcursor": [0.0],
            "rankingMetric": "eye_height_worst_v"
        });
        let sweep_req_path = root.0.join("gate2_pam4_sweep.json");
        fs::write(&sweep_req_path, serde_json::to_vec_pretty(&sweep_req).unwrap()).unwrap();
        let sweep_out = root.0.join("gate2_pam4_sweep_out");
        let sweep = cli(&[
            "channel",
            "sweep",
            sweep_req_path.to_str().unwrap(),
            "--output-dir",
            sweep_out.to_str().unwrap(),
            "--channel-policy",
            "idem-state-space-v1",
        ]);
        assert!(sweep.status.success(), "{sweep:?}");
        let sweep_meta: Value =
            serde_json::from_slice(&fs::read(sweep_out.join("meta.json")).unwrap()).unwrap();
        assert_eq!(sweep_meta["channelPolicy"], "idem-state-space-v1");
        assert_eq!(sweep_meta["totalCandidates"], 4);
        assert_eq!(sweep_meta["validCandidates"], 4);
        assert!(sweep_meta["optimalEyeHeightV"].as_f64().unwrap() > 0.05);
        assert!(sweep_out.join("sweep-results.csv").is_file());
        let sweep_receipt: Value =
            serde_json::from_slice(&fs::read(sweep_out.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(sweep_receipt["channel_policy"], "idem-state-space-v1");
        assert_eq!(sweep_receipt["status"], "complete");
    }

    fn dd4_wave_extend(wave: &mut Vec<f64>, val: f64, count: usize) {
        wave.extend(std::iter::repeat_n(val, count));
    }

    // --- Fixtures from the field defect report ------------------------------
    //
    // `aedt_hfss_1pt.s4p` is a real AEDT 2026.1 HFSS 3D Layout export. The
    // other four are **not**: `aedt_hfss_0_64ghz_dc.s4p`,
    // `aedt_hfss_1_64ghz_nodc.s4p`, `uniform_0_01_02_03.s4p` and
    // `nonuniform_0_01_05_10.s4p` are synthetic 0.125 GHz / 4-point sweeps built
    // by copying that single measured row (`DEFECTS.md` in the fixture source
    // directory says so), and they exist only to exercise the parser, the grid
    // handling and the port map. `ads2027_rlgc_0_40ghz_dc.s2p` is a real
    // Keysight ADS 2027 `hpeesofsim` AC solve of a 0.25 m RLGC line: 801 points,
    // 0–40 GHz, with DC, and it is frequency dependent.
    //
    // Every fixture is copied out of `crates/sipi-pybert-direct/tests/fixtures/`
    // into the per-test directory so the request's relative `filePath` resolves.
    // Nothing is re-generated here.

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

    /// Request for the golden ADS channel: 0.125 GHz grid, 40 GHz band,
    /// 8 ns impulse, no window.
    fn golden_request(file: &str) -> Value {
        let mut request: Value = serde_json::from_slice(TEMPLATE_TOUCHSTONE).unwrap();
        request["timebase"]["nbits"] = 256.into();
        request["channel"]["value"] = serde_json::json!({
            "filePath": file,
            "referenceImpedance": 50.0,
            "sourceImpedance": 50.0,
            "loadImpedance": 50.0,
            "applyRaisedCosineWindow": false,
            "frequencyStepHz": 125e6,
            "frequencyMaxHz": 40e9,
            "impulseLength": 8e-9
        });
        request
    }

    /// Write the golden fixture minus its measured 0 Hz row.
    ///
    /// Only the DC row is dropped: the next point stays at 0.05 GHz so the
    /// remaining sweep is still dense enough for the magnitude extrapolation to
    /// land close to the measured `S21(0)`.
    fn golden_without_dc(root: &Temp, name: &str) -> String {
        golden_truncated(root, name, 0.05, 1)
    }

    /// Write the golden fixture with every measured row below `cut_ghz`
    /// dropped. No S value is altered; only rows are removed.
    fn golden_truncated(root: &Temp, name: &str, cut_ghz: f64, minimum_rows: usize) -> String {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../sipi-pybert-direct/tests/fixtures/ads2027_rlgc_0_40ghz_dc.s2p");
        let text = fs::read_to_string(&source).unwrap();
        let mut lines = text
            .lines()
            .filter(|line| line.starts_with('!') || line.starts_with('#'))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        lines.push(
            "! Derived from ads2027_rlgc_0_40ghz_dc.s2p by dropping every measured row".into(),
        );
        lines.push(format!("! below {cut_ghz} GHz. No S value was altered."));
        let data = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter(|line| !line.starts_with('!') && !line.starts_with('#'))
            .filter(|line| {
                let frequency_ghz = line
                    .split_whitespace()
                    .next()
                    .and_then(|field| field.parse::<f64>().ok())
                    .unwrap_or(f64::NAN);
                frequency_ghz >= cut_ghz - 1e-12
            })
            .collect::<Vec<_>>();
        assert!(data.len() >= minimum_rows, "{} rows left", data.len());
        lines.extend(data.into_iter().map(str::to_owned));
        fs::write(root.0.join(name), lines.join("\n") + "\n").unwrap();
        name.to_owned()
    }

    /// Write the golden fixture decimated to `step_ghz` starting at
    /// `start_ghz`. Only rows are removed; no S value is altered.
    ///
    /// The golden file is a 0.05 GHz sweep, so a coarser step is a plain
    /// row filter. Starting at 0.75 GHz with a 0.5 GHz step puts the first
    /// measured point at `f_min / df = 1.5`, the case where the phase unwrap
    /// has to decide between a -200 deg and a +160 deg step.
    fn golden_decimated(
        root: &Temp,
        name: &str,
        step_ghz: f64,
        start_ghz: f64,
        minimum_rows: usize,
    ) -> String {
        golden_decimated_band(root, name, step_ghz, start_ghz, f64::INFINITY, minimum_rows)
    }

    /// Same as `golden_decimated`, but also drops every row above `end_ghz`.
    ///
    /// Comparing two decimations of the same sweep is only meaningful when both
    /// stop at the same band edge: the golden file ends at 40 GHz, and a grid
    /// starting at 0.75 GHz reaches 39.75 GHz while one starting at 0.05 GHz
    /// reaches 40 GHz, so the unclipped pair differs by the last 0.25 GHz of
    /// channel rather than by the decimation. Clipping both to one edge makes
    /// the comparison measure what it claims to.
    fn golden_decimated_band(
        root: &Temp,
        name: &str,
        step_ghz: f64,
        start_ghz: f64,
        end_ghz: f64,
        minimum_rows: usize,
    ) -> String {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../sipi-pybert-direct/tests/fixtures/ads2027_rlgc_0_40ghz_dc.s2p");
        let text = fs::read_to_string(&source).unwrap();
        let mut lines = text
            .lines()
            .filter(|line| line.starts_with('!') || line.starts_with('#'))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        lines.push(
            "! Derived from ads2027_rlgc_0_40ghz_dc.s2p by keeping every measured row on the"
                .into(),
        );
        lines.push(format!(
            "! {step_ghz} GHz grid starting at {start_ghz} GHz up to {end_ghz} GHz. \
             No S value was altered."
        ));
        let data = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter(|line| !line.starts_with('!') && !line.starts_with('#'))
            .filter(|line| {
                let frequency_ghz = line
                    .split_whitespace()
                    .next()
                    .and_then(|field| field.parse::<f64>().ok())
                    .unwrap_or(f64::NAN);
                if frequency_ghz < start_ghz - 1e-12 || frequency_ghz > end_ghz + 1e-12 {
                    return false;
                }
                let offset = (frequency_ghz - start_ghz) / step_ghz;
                (offset - offset.round()).abs() < 1e-6
            })
            .collect::<Vec<_>>();
        assert!(
            data.len() >= minimum_rows,
            "{name}: {} rows left, expected at least {minimum_rows}",
            data.len()
        );
        lines.extend(data.into_iter().map(str::to_owned));
        fs::write(root.0.join(name), lines.join("\n") + "\n").unwrap();
        name.to_owned()
    }

    /// Run one golden-file request and read back the three numbers these
    /// regression tests compare.
    fn golden_outcome(root: &Temp, file: &str, name: &str, step_hz: f64) -> GoldenOutcome {
        golden_outcome_band(root, file, name, step_hz, 40e9)
    }

    /// Same as `golden_outcome`, with the simulation band edge chosen so two
    /// runs of different measured grids can be compared over the same band.
    fn golden_outcome_band(
        root: &Temp,
        file: &str,
        name: &str,
        step_hz: f64,
        max_hz: f64,
    ) -> GoldenOutcome {
        let mut request = golden_request(file);
        request["channel"]["value"]["frequencyStepHz"] = serde_json::json!(step_hz);
        request["channel"]["value"]["frequencyMaxHz"] = serde_json::json!(max_hz);
        let output = root.run_touchstone(&serde_json::to_vec(&request).unwrap(), name);
        assert!(output.status.success(), "{name}: {output:?}");
        let dir = root.0.join(name);
        let meta = meta_at(&dir);
        let coverage = meta["diagnostics"]["touchstone_network"]["frequency_grid_coverage"].clone();
        let resampling =
            meta["diagnostics"]["touchstone_network"]["stages"][0]["resampling"].clone();
        let (headers, rows) = csv(dir.join("channel-impulse.csv"));
        assert_eq!(headers, vec!["time_s", "channel_impulse_v_per_v"]);
        let dc_sum: f64 = rows.iter().map(|row| row[1]).sum();
        let (wave_headers, wave_rows) = csv(dir.join("waveforms.csv"));
        let rx_index = wave_headers
            .iter()
            .position(|header| header == "rx_output_v")
            .unwrap();
        let rx = wave_rows
            .iter()
            .map(|row| row[rx_index])
            .collect::<Vec<_>>();
        let pp = rx.iter().copied().fold(f64::NEG_INFINITY, f64::max)
            - rx.iter().copied().fold(f64::INFINITY, f64::min);
        GoldenOutcome {
            coverage,
            resampling,
            dc_sum,
            pp,
            rx,
        }
    }

    struct GoldenOutcome {
        coverage: Value,
        resampling: Value,
        dc_sum: f64,
        pp: f64,
        rx: Vec<f64>,
    }

    /// Measured `S21(0)` of the golden file, written by ADS itself.
    const GOLDEN_DC_GAIN: f64 = 0.9680471736102;

    #[test]
    fn golden_ads_channel_recovers_the_dc_sign_past_ninety_degrees_of_rotation() {
        // D1c: the magnitude half of the DC fix was right but the sign was
        // taken from Re(S21(f_min)), which is a product of phase rotation, not
        // a DC property. Truncating the real golden sweep at 0.25 GHz puts the
        // first measured S21 at 0.966014 @ -100.001 deg, i.e. Re = -0.167769,
        // and the old rule returned a DC gain of -0.969396 for a true +0.968047.
        // The whole channel came out inverted.
        let root = Temp::new();
        let with_dc_file = fixture(&root, "ads2027_rlgc_0_40ghz_dc.s2p");
        let truncated = golden_truncated(&root, "ads2027_rlgc_0_25ghz.s2p", 0.25, 796);

        let reference = golden_outcome(&root, &with_dc_file, "sign_with_dc", 500e6);
        let truncated_outcome = golden_outcome(&root, &truncated, "sign_from_025ghz", 500e6);

        // The DC gain keeps its sign and its magnitude.
        assert!(
            truncated_outcome.dc_sum > 0.0,
            "DC gain came out {} — the channel is inverted",
            truncated_outcome.dc_sum
        );
        // 1.35e-3 is the accuracy the linear magnitude fit can reach from a
        // 0.25 GHz band edge: this fixture's RLGC is a piecewise-linear table
        // with a breakpoint at 0.1 GHz, where |S21| flattens out, and that
        // breakpoint is invisible from 0.25 GHz up. The point of this test is
        // the sign, which used to be wrong by 2.0, not the third digit.
        assert!(
            (truncated_outcome.dc_sum - GOLDEN_DC_GAIN).abs() < 2e-3,
            "sum(channel_impulse) = {} vs measured DC gain {GOLDEN_DC_GAIN}",
            truncated_outcome.dc_sum
        );

        let extrapolation = &truncated_outcome.coverage["dc_magnitude_extrapolation"];
        assert_eq!(extrapolation["method"], "linear_phase_deembedded_extrapolation");
        let stage_s21 = &extrapolation["stages"][0]["s21"];
        assert!(
            stage_s21["value_re"].as_f64().unwrap() > 0.0,
            "stage S21 DC bin must be positive: {stage_s21}"
        );
        assert_eq!(stage_s21["value_im"], 0.0);
        // phi_0 of a lossless line is 0; the fitted delay is the line's own.
        assert!(
            extrapolation["phase_fit_deg"].as_f64().unwrap().abs() < 0.1,
            "{extrapolation}"
        );
        assert!(
            (extrapolation["group_delay_s"].as_f64().unwrap() - 1.111109e-9).abs() < 1e-12,
            "{extrapolation}"
        );
        assert!(extrapolation["points_used_phase"].as_u64().unwrap() >= 2);

        // S11 was wrong the same way: the old rule gave -0.0048 where the true
        // DC reflection is +0.007264.
        let stage_s11 = &extrapolation["stages"][0]["s11"];
        assert!(
            stage_s11["value_re"].as_f64().unwrap() > 0.0,
            "stage S11 DC bin must be positive: {stage_s11}"
        );

        // Dropping 0.25 GHz of sweep must not move the link result.
        let relative = (truncated_outcome.pp - reference.pp).abs() / reference.pp;
        assert!(
            relative < 0.01,
            "rx peak-to-peak moved {:.4}% when the sweep was cut at 0.25 GHz",
            relative * 100.0
        );
    }

    #[test]
    fn grid_points_below_the_measured_band_are_extrapolated_not_held() {
        // D1d: 0 < f < f_min used to copy the lowest measured sample. On an
        // electrically long channel that is a different phasor, not "the
        // closest data point": S21(1 GHz) = 0.955963 @ -40 deg standing in for
        // S21(0.5 GHz) = 0.962644 @ +160 deg moved rx peak-to-peak by 28 % in
        // the audit probe and by 36 % on this 32 Gb/s PRBS-9 run. Putting the
        // zero-order hold back makes this test fail at 35.8 %.
        let root = Temp::new();
        let with_dc_file = fixture(&root, "ads2027_rlgc_0_40ghz_dc.s2p");
        let truncated = golden_truncated(&root, "ads2027_rlgc_1ghz.s2p", 1.0, 781);

        // One grid point below the band edge: 0.5 GHz.
        let reference = golden_outcome(&root, &with_dc_file, "band_with_dc", 500e6);
        let truncated_outcome = golden_outcome(&root, &truncated, "band_from_1ghz", 500e6);

        let resampling = &truncated_outcome.resampling;
        // Two grid points sit below the 1 GHz band edge: f = 0 and 0.5 GHz.
        // Both are extrapolated; the old code held the measured sample at both
        // and only counted the 0.5 GHz one, which is where the +1 came from.
        assert_eq!(resampling["held_below_band_points"], 2);
        assert_eq!(resampling["simulation_points"], 81);
        let exact = resampling["exact_points"].as_u64().unwrap();
        let interpolated = resampling["interpolated_points"].as_u64().unwrap();
        let below = resampling["held_below_band_points"].as_u64().unwrap();
        assert_eq!(exact + interpolated + below, 81);
        assert_eq!(exact, 79);
        assert_eq!(interpolated, 0);
        assert!(
            resampling["held_below_band_warning"].is_string(),
            "{resampling}"
        );
        assert!(
            resampling["held_below_band_rule"]
                .as_str()
                .unwrap()
                .contains("de-delayed DC model"),
            "{resampling}"
        );

        let relative = (truncated_outcome.pp - reference.pp).abs() / reference.pp;
        assert!(
            relative < 0.01,
            "rx peak-to-peak moved {:.4}% when the sweep was cut at 1 GHz",
            relative * 100.0
        );
        let worst = truncated_outcome
            .rx
            .iter()
            .zip(&reference.rx)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(worst < 0.01, "max |delta rx| = {worst}");
    }

    #[test]
    fn resampling_counters_partition_the_grid_exactly() {
        // D1c follow-up: exact + interpolated + held summed to
        // simulation_points + 1 because the synthesized f = 0 bin was counted
        // as an interpolated point on top of the real interpolation.
        let root = Temp::new();
        let with_dc_file = fixture(&root, "ads2027_rlgc_0_40ghz_dc.s2p");
        let truncated = golden_truncated(&root, "ads2027_rlgc_0_5ghz.s2p", 0.5, 791);
        for (name, file, step) in [
            ("count_with_dc", with_dc_file.as_str(), 125e6),
            ("count_from_05ghz", truncated.as_str(), 125e6),
        ] {
            let outcome = golden_outcome(&root, file, name, step);
            let resampling = &outcome.resampling;
            let exact = resampling["exact_points"].as_u64().unwrap();
            let interpolated = resampling["interpolated_points"].as_u64().unwrap();
            let below = resampling["held_below_band_points"].as_u64().unwrap();
            let simulation = resampling["simulation_points"].as_u64().unwrap();
            assert_eq!(
                exact + interpolated + below,
                simulation,
                "{name}: {exact} + {interpolated} + {below} != {simulation}"
            );
        }
    }

    #[test]
    fn golden_ads_channel_synthesizes_a_real_dc_gain_instead_of_projecting_phase() {
        // D1: the AEDT fixtures are frequency flat, so a DC bin built from
        // Re(S21) looks fine on them. On the real ADS 2027 RLGC channel S21 has
        // already rotated 20 deg at 0.05 GHz, and copying its real part put the
        // DC gain 6 % low (sum of the impulse response 0.732 instead of 0.968,
        // a 24 % error).
        //
        // This case only reaches -20 deg of rotation, so it does NOT cover the
        // sign defect; `golden_ads_channel_recovers_the_dc_sign_past_ninety_degrees_of_rotation`
        // does.
        let root = Temp::new();
        let with_dc_file = fixture(&root, "ads2027_rlgc_0_40ghz_dc.s2p");
        let without_dc_file = golden_without_dc(&root, "ads2027_rlgc_0_40ghz_nodc.s2p");

        let with_dc = golden_outcome(&root, &with_dc_file, "golden_with_dc", 125e6);
        let no_dc = golden_outcome(&root, &without_dc_file, "golden_without_dc", 125e6);

        assert!((with_dc.dc_sum - GOLDEN_DC_GAIN).abs() < 1e-3, "{}", with_dc.dc_sum);
        assert!((no_dc.dc_sum - GOLDEN_DC_GAIN).abs() < 1e-3, "{}", no_dc.dc_sum);

        // The synthesized DC bin is real: no phase was carried over from the
        // lowest measured point.
        let extrapolation = &no_dc.coverage["dc_magnitude_extrapolation"];
        assert_eq!(extrapolation["phase_deg"], 0.0);
        assert_eq!(extrapolation["method"], "linear_phase_deembedded_extrapolation");
        assert!(extrapolation["points_used"].as_u64().unwrap() >= 2);
        assert!(extrapolation["points_used_phase"].as_u64().unwrap() >= 2);
        let stage_s21 = &extrapolation["stages"][0]["s21"];
        assert_eq!(stage_s21["value_im"], 0.0);
        assert!(
            (stage_s21["value_re"].as_f64().unwrap() - GOLDEN_DC_GAIN).abs() < 1e-3,
            "{stage_s21}"
        );
        assert_eq!(no_dc.coverage["dc_measured"], false);
        assert_eq!(no_dc.coverage["dc_synthesized"], true);
        assert_eq!(no_dc.coverage["dc_method"], "lowest_measured_frequency_held_at_dc");
        assert_eq!(with_dc.coverage["dc_measured"], true);
        assert_eq!(with_dc.coverage["dc_synthesized"], false);
        assert_eq!(with_dc.coverage["dc_method"], "measured_f=0");

        // Dropping the measured DC row must not move the link result.
        let relative = (no_dc.pp - with_dc.pp).abs() / with_dc.pp;
        assert!(
            relative < 0.01,
            "rx peak-to-peak moved {:.4}% between the DC and no-DC variants",
            relative * 100.0
        );

        // The phase rotation the resampler has to walk is reported, and the
        // warning names it instead of leaving max_abs_error_estimate as the
        // only, misleading, number.
        let resampling = &no_dc.resampling;
        let phase_step = resampling["max_phase_step_deg"].as_f64().unwrap();
        assert!((phase_step - 20.0).abs() < 0.5, "{phase_step}");
        assert!(resampling["max_abs_error_estimate"].is_number());
        assert!(resampling["chord_attenuation_warning"].is_string());
        assert!(resampling["max_abs_error_estimate_scope"].is_string());
    }

    #[test]
    fn aliased_phase_steps_keep_the_dc_sign_on_the_real_ads_channel() {
        // D1e: folding a measured step into (-180, 180] is ambiguous once the
        // step exceeds 180 deg. The real ADS channel rotates -200 deg per point
        // when decimated to a 0.5 GHz grid starting at 0.75 GHz, so the fold
        // reports +160 deg, the fitted slope carries a +360/df bias and the
        // intercept lands on +179.999 deg. Before the causal branch the DC gain
        // came out -0.964950 for a true +0.968047 and the whole channel was
        // inverted, with no warning anywhere in meta.json.
        let root = Temp::new();
        // Both decimations stop at the same band edge. The golden sweep runs to
        // 40 GHz, but a grid starting at 0.75 GHz only lands on 39.75 GHz, so
        // an unclipped pair would differ by 0.25 GHz of channel as well as by
        // the decimation — the reference's extra band edge is worth 3.8 % of
        // rx peak-to-peak on its own, which would hide any real regression.
        let decimated =
            golden_decimated_band(&root, "ads2027_rlgc_0p5ghz_step.s2p", 0.5, 0.75, 39.75, 79);
        let reference =
            golden_decimated_band(&root, "ads2027_rlgc_0p05ghz_step.s2p", 0.05, 0.75, 39.75, 781);

        // Same simulation grid and same band edge for both runs, so the only
        // difference is how densely the channel was measured.
        let aliased = golden_outcome_band(&root, &decimated, "alias_0p5ghz_step", 500e6, 39.75e9);
        let truth = golden_outcome_band(&root, &reference, "alias_0p05ghz_step", 500e6, 39.75e9);

        // The sign is the point of this test.
        assert!(
            aliased.dc_sum > 0.0,
            "sum(channel_impulse) = {} — the DC gain lost its sign to the phase alias",
            aliased.dc_sum
        );
        // 2e-3 is what the three-point linear |S| fit can reach from this band
        // edge: |S21| of this fixture is convex in f, so a chord through three
        // points extrapolated to 0 Hz lands 3.1e-3 low from a 0.5 GHz step and
        // 1.3e-3 high from a 0.05 GHz step. The sign and the phase are what this
        // test locks; the magnitude window is shared with the tests above.
        assert!(
            (aliased.dc_sum - GOLDEN_DC_GAIN).abs() < 5e-3,
            "sum(channel_impulse) = {} vs measured DC gain {GOLDEN_DC_GAIN}",
            aliased.dc_sum
        );
        assert!(
            (truth.dc_sum - GOLDEN_DC_GAIN).abs() < 2e-3,
            "dense reference sum(channel_impulse) = {} vs {GOLDEN_DC_GAIN}",
            truth.dc_sum
        );
        let extrapolation = &aliased.coverage["dc_magnitude_extrapolation"];
        assert_eq!(extrapolation["method"], "linear_phase_deembedded_extrapolation");
        let stage_s21 = &extrapolation["stages"][0]["s21"];
        assert!(
            stage_s21["value_re"].as_f64().unwrap() > 0.0,
            "stage S21 DC bin must be positive: {stage_s21}"
        );
        assert!(
            extrapolation["phase_fit_deg"].as_f64().unwrap().abs() < 1.0,
            "phi_0 must be near 0 for a line, not near a half turn: {extrapolation}"
        );
        assert!(
            extrapolation["group_delay_s"].as_f64().unwrap() > 0.0,
            "a passive line has a positive group delay: {extrapolation}"
        );
        assert!(
            (extrapolation["group_delay_s"].as_f64().unwrap() - 1.111110e-9).abs() < 1e-12,
            "{extrapolation}"
        );
        // The alias itself must be recorded, not just survived. The folded
        // rotation reports 160 deg, which is below every 180 deg test, so only
        // the DC fit's own counter can say the sweep was decoded.
        assert_eq!(stage_s21["aliased_steps"].as_u64().unwrap(), 2, "{stage_s21}");
        assert!(
            aliased.resampling["phase_alias_warning"].is_string(),
            "an aliased sweep must warn: {}",
            aliased.resampling
        );
        assert_eq!(aliased.resampling["phase_alias_threshold_deg"], 180.0);
        // The dense reference is not aliased and must not warn.
        assert!(
            truth.resampling["phase_alias_warning"].is_null(),
            "{}",
            truth.resampling
        );
        assert_eq!(
            truth.coverage["dc_magnitude_extrapolation"]["stages"][0]["s21"]["aliased_steps"],
            0
        );

        // Decimating the sweep by 10x must not move the link result now that
        // the phasor is interpolated along its arc instead of across a chord
        // that crosses the origin. Measured on the band-matched pair above the
        // two runs agree to 0.008 %; the 1 % allowance is for the interpolant,
        // not for a band-edge mismatch, which the clipping above removes.
        let relative = (aliased.pp - truth.pp).abs() / truth.pp;
        assert!(
            relative < 0.01,
            "rx peak-to-peak moved {:.4}% when the sweep was decimated to 0.5 GHz steps",
            relative * 100.0
        );
    }

    #[test]
    fn an_aliased_sweep_whose_causal_branch_is_impossible_is_refused() {
        // The causal branch resolves the alias by assuming passivity. When that
        // assumption produces an impossible fit — here the real ADS channel
        // decimated to a 1 GHz step from 2.5 GHz, whose fitted delay of 0.111 ns
        // is plausible but whose intercept lands on +179.999 deg, so the DC gain
        // of a through path comes out negative — the run must stop instead of
        // writing a sign nobody can defend.
        //
        // Note that this sweep reports `aliased_steps == 0` in the DC fit: its
        // true rotation is -400 deg per point, which folds to -40 deg, and a
        // -40 deg step is never counted as an alias. That is exactly why the
        // refusal cannot be keyed off that counter — see
        // `test_the_turn_lattice_not_the_alias_counter_decides_the_dc_sign` in
        // sipi-channel. The discriminator is the whole-turn lattice: here
        // f_min / df = 2.5 is not an integer, so a whole-turn shift moves phi_0
        // onto a different residue and the sign is a coin flip.
        let root = Temp::new();
        let decimated = golden_decimated(&root, "ads2027_rlgc_1ghz_step.s2p", 1.0, 2.5, 38);
        let mut request = golden_request(&decimated);
        request["channel"]["value"]["frequencyStepHz"] = serde_json::json!(500e6);
        let output = root.run_touchstone(&serde_json::to_vec(&request).unwrap(), "alias_refused");

        assert_eq!(
            output.status.code(),
            Some(2),
            "a refused DC synthesis is invalid input, not a crash: {output:?}"
        );
        let dir = root.0.join("alias_refused");
        let meta = meta_at(&dir);
        assert_eq!(meta["schema"], "sipi.channel.dc-synthesis-refusal.v1");
        assert_eq!(meta["status"], "refused");
        assert_eq!(meta["dc_bin_synthesized"], false);
        assert_eq!(meta["stage"], "primary_touchstone");
        assert_eq!(meta["parameter"], "s12");
        assert_eq!(meta["source_frequency_hz"], 2.5e9);
        // The refusal record names the grid the fit saw, so the reader can check
        // the bound: 1 GHz step, 38 measured rows from 2.5 to 39.5 GHz.
        assert_eq!(meta["measured_step_hz"], 1e9);
        assert_eq!(meta["measured_rows"], 38);
        let cause = meta["cause"].as_str().unwrap();
        assert!(cause.contains("negative_transmission_dc_gain"), "{cause}");
        assert!(meta["rule"].is_string());
        assert!(meta["remedy"].is_string());

        // A refused run must not leave a finished-looking artifact behind.
        for artifact in ["waveforms.csv", "channel-impulse.csv", "receipt.json"] {
            assert!(
                !dir.join(artifact).exists(),
                "{artifact} was written for a refused run"
            );
        }
    }

    #[test]
    fn a_real_polarity_inversion_is_accepted_and_keeps_its_negative_dc_gain() {
        // D1f: a differential pair crossed the wrong way, a reversed
        // transformer or swapped connector pins all give S21(0) = -1. That is
        // physics, not a decoding failure. This fixture is a lossless line with
        // tau = 222.222 ps and a 180 deg polarity swap, measured on a 50 MHz
        // grid from 1 GHz, so f_min / df = 20 is a whole number: every
        // whole-turn alias shifts phi_0 by -360 * 20 = a whole number of turns,
        // the fitted intercept cannot change residue, and the negative sign is
        // measured rather than decoded. The run must write -1, not refuse.
        let root = Temp::new();
        let tau = 2.0f64 / 9.0 * 1e-9;
        let mut lines = vec![
            "! Synthetic lossless line with a polarity inversion.".to_owned(),
            "! S21 = -exp(-j*2*pi*tau*f), tau = 222.2222 ps, so truth S21(0) = -1.0.".to_owned(),
            "! 50 MHz step from 1 GHz: f_min / df = 20, a whole number of turns.".to_owned(),
            "# GHz S RI R 50.0".to_owned(),
        ];
        for index in 0..781 {
            let frequency_ghz = 1.0 + 0.05 * index as f64;
            let phase = -2.0 * std::f64::consts::PI * tau * frequency_ghz * 1e9
                + std::f64::consts::PI;
            lines.push(format!(
                "{frequency_ghz:.6e} 0.0 0.0 {:.12e} {:.12e} {:.12e} {:.12e} 0.0 0.0",
                phase.cos(),
                phase.sin(),
                phase.cos(),
                phase.sin()
            ));
        }
        fs::write(root.0.join("polarity_inverted.s2p"), lines.join("\n") + "\n").unwrap();

        let mut request = golden_request("polarity_inverted.s2p");
        request["channel"]["value"]["frequencyStepHz"] = serde_json::json!(500e6);
        let output =
            root.run_touchstone(&serde_json::to_vec(&request).unwrap(), "polarity_inverted");
        assert!(
            output.status.success(),
            "a real polarity inversion must not be refused: {output:?}"
        );

        let dir = root.0.join("polarity_inverted");
        let meta = meta_at(&dir);
        let (headers, rows) = csv(dir.join("channel-impulse.csv"));
        assert_eq!(headers, vec!["time_s", "channel_impulse_v_per_v"]);
        let dc_sum: f64 = rows.iter().map(|row| row[1]).sum();
        assert!(
            (dc_sum + 1.0).abs() < 1e-9,
            "sum(channel_impulse) = {dc_sum}, truth is -1.0 — the inversion was lost"
        );
        let extrapolation = &meta["diagnostics"]["touchstone_network"]["frequency_grid_coverage"]
            ["dc_magnitude_extrapolation"];
        let stage_s21 = &extrapolation["stages"][0]["s21"];
        assert!(
            stage_s21["value_re"].as_f64().unwrap() < 0.0,
            "stage S21 DC bin must keep the measured negative sign: {stage_s21}"
        );
        assert!(
            (stage_s21["value_re"].as_f64().unwrap() + 1.0).abs() < 1e-9,
            "{stage_s21}"
        );
        // The sign here was measured, not decoded: nothing was folded, so the
        // alias counter is zero and no warning is warranted.
        assert_eq!(stage_s21["aliased_steps"].as_u64().unwrap(), 0, "{stage_s21}");
        assert!(
            extrapolation["phase_fit_deg"].as_f64().unwrap().abs() > 179.9,
            "phi_0 must sit at the half turn of the inversion: {extrapolation}"
        );
        assert!(
            (extrapolation["group_delay_s"].as_f64().unwrap() - tau).abs() < 1e-12,
            "{extrapolation}"
        );
        let resampling =
            meta["diagnostics"]["touchstone_network"]["stages"][0]["resampling"].clone();
        assert!(
            resampling["phase_alias_warning"].is_null(),
            "an unaliased sweep must not warn: {resampling}"
        );
    }

    #[test]
    fn a_coarse_step_over_a_long_delay_blames_the_grid_not_the_channel() {
        // D1g: the one-turn-per-step bound is a property of the measurement
        // grid. A 10 ns channel needs a step below 100 MHz to be representable;
        // on a 0.5 GHz step the fit can only see a sub-turn delay, so the run
        // must stop — and say that the grid is too coarse, not that the
        // channel is broken. The head is deliberately non-uniform (1.0, 1.5,
        // 1.6, then 2.1 GHz upward) so the three-point fit window sees steps of
        // 1800, 360 and 1800 deg: the fitted delay lands at 2.90 ns, past the
        // 2 ns bound, which a uniformly sampled 10 ns line would hide. The
        // delay is 9.997 ns rather than exactly 10 ns so no measured step is a
        // whole multiple of a turn, which would make the fold arithmetic
        // degenerate and hide the bound behind a rounding artefact.
        let root = Temp::new();
        let tau = 9.997e-9;
        let mut frequencies = vec![1.0_f64, 1.5, 1.6];
        let mut frequency = 2.1_f64;
        while frequency <= 40.0 {
            frequencies.push(frequency);
            frequency += 0.5;
        }
        let mut lines = vec![
            "! Synthetic cable, |S21| = 1, tau = 9.997 ns, no DC row.".to_owned(),
            "! Head 1.0/1.5/1.6 GHz then a 0.5 GHz step: truth S21(0) = +1.".to_owned(),
            "# GHz S RI R 50.0".to_owned(),
        ];
        for frequency_ghz in &frequencies {
            let phase = -2.0 * std::f64::consts::PI * tau * frequency_ghz * 1e9;
            lines.push(format!(
                "{frequency_ghz:.6e} 0.0 0.0 {:.12e} {:.12e} {:.12e} {:.12e} 0.0 0.0",
                phase.cos(),
                phase.sin(),
                phase.cos(),
                phase.sin()
            ));
        }
        fs::write(root.0.join("long_delay.s2p"), lines.join("\n") + "\n").unwrap();

        let mut request = golden_request("long_delay.s2p");
        request["channel"]["value"]["frequencyStepHz"] = serde_json::json!(500e6);
        let output = root.run_touchstone(&serde_json::to_vec(&request).unwrap(), "long_delay");
        assert_eq!(
            output.status.code(),
            Some(2),
            "a delay the grid cannot resolve is invalid input, not a crash: {output:?}"
        );
        let dir = root.0.join("long_delay");
        let meta = meta_at(&dir);
        assert_eq!(meta["schema"], "sipi.channel.dc-synthesis-refusal.v1");
        assert_eq!(meta["status"], "refused");
        assert_eq!(meta["dc_bin_synthesized"], false);
        assert_eq!(meta["measured_step_hz"], 500e6);
        let cause = meta["cause"].as_str().unwrap();
        assert!(cause.contains("group_delay_beyond_bound"), "{cause}");
        // The message must name the grid, the one-turn allowance, the delay it
        // cannot resolve, and the step that would resolve it.
        assert!(cause.contains("measured step of 500000000 Hz"), "{cause}");
        assert!(cause.contains("one turn (2 ns)"), "{cause}");
        assert!(cause.contains("cannot resolve a 2.900225806451613 ns channel"), "{cause}");
        assert!(
            cause.contains("the grid is too coarse for the delay, not the channel at fault"),
            "{cause}"
        );
        assert!(cause.contains("Supply a frequency step below 344800738"), "{cause}");
        // The bound is about the grid, so the remedy must not read as "your
        // channel is invalid".
        let remedy = meta["remedy"].as_str().unwrap();
        assert!(remedy.contains("denser sweep"), "{remedy}");
        for artifact in ["waveforms.csv", "channel-impulse.csv", "receipt.json"] {
            assert!(!dir.join(artifact).exists(), "{artifact} was written for a refused run");
        }
    }

    #[test]
    fn synthetic_alias_above_180_degrees_per_step_keeps_a_positive_dc_gain() {
        // A lossless line whose phase rotates -200 deg per measured point. Its
        // true DC gain is +1 by construction; the fold reports +160 deg, and
        // before the causal branch the DC gain came out -1 with a negative
        // fitted group delay.
        let root = Temp::new();
        let tau = 200.0f64 / 360.0 / 1e9;
        let mut lines = vec![
            "! Synthetic lossless line, S21 = exp(-j*2*pi*tau*f), |S21| = 1.".to_owned(),
            "! 1 GHz step from 2.5 GHz rotates -200 deg per point, past the 180 deg".to_owned(),
            "! the principal interval can resolve. Truth: DC gain +1, tau = 0.5555556 ns."
                .to_owned(),
            "# GHz S RI R 50.0".to_owned(),
        ];
        for index in 0..38 {
            let frequency_ghz = 2.5 + index as f64;
            let phase = -2.0 * std::f64::consts::PI * tau * frequency_ghz * 1e9;
            lines.push(format!(
                "{frequency_ghz:.6e} 0.0 0.0 {:.12e} {:.12e} {:.12e} {:.12e} 0.0 0.0",
                phase.cos(),
                phase.sin(),
                phase.cos(),
                phase.sin()
            ));
        }
        fs::write(root.0.join("alias_200deg.s2p"), lines.join("\n") + "\n").unwrap();

        let mut request = golden_request("alias_200deg.s2p");
        request["channel"]["value"]["frequencyStepHz"] = serde_json::json!(500e6);
        let output = root.run_touchstone(&serde_json::to_vec(&request).unwrap(), "alias_200deg");
        assert!(output.status.success(), "{output:?}");

        let dir = root.0.join("alias_200deg");
        let meta = meta_at(&dir);
        let (headers, rows) = csv(dir.join("channel-impulse.csv"));
        assert_eq!(headers, vec!["time_s", "channel_impulse_v_per_v"]);
        let dc_sum: f64 = rows.iter().map(|row| row[1]).sum();
        assert!(
            dc_sum > 0.0,
            "sum(channel_impulse) = {dc_sum} — a lossless line's DC gain cannot be negative"
        );
        assert!((dc_sum - 1.0).abs() < 1e-6, "sum(channel_impulse) = {dc_sum}");
        let extrapolation = &meta["diagnostics"]["touchstone_network"]["frequency_grid_coverage"]
            ["dc_magnitude_extrapolation"];
        let stage_s21 = &extrapolation["stages"][0]["s21"];
        assert!(
            stage_s21["value_re"].as_f64().unwrap() > 0.0,
            "stage S21 DC bin must be positive: {stage_s21}"
        );
        assert!(
            extrapolation["phase_fit_deg"].as_f64().unwrap().abs() < 1e-6,
            "{extrapolation}"
        );
        assert!(
            (extrapolation["group_delay_s"].as_f64().unwrap() - tau).abs() < 1e-15,
            "{extrapolation}"
        );
        assert_eq!(stage_s21["aliased_steps"].as_u64().unwrap(), 2, "{stage_s21}");
        let resampling = &meta["diagnostics"]["touchstone_network"]["stages"][0]["resampling"];
        assert!(
            resampling["phase_alias_warning"].is_string(),
            "an aliased sweep must warn: {resampling}"
        );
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
