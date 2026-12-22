use std::fs;
use std::io;
use std::path::Path;

const RAPL_PATHS: &[&str] = &["/sys/class/powercap/intel-rapl:0"];
const RULES_PATH: &str = "/etc/udev/rules.d/80-hp250g6-hw.rules";

fn write_and_verify_rapl_node(path: &Path, target_uw: u64) -> Result<(), String> {
    fs::write(path, format!("{target_uw}\n"))
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    let rb = fs::read_to_string(path)
        .map_err(|e| format!("readback {}: {e}", path.display()))?;
    let actual = rb
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("parse readback {} ('{}'): {e}", path.display(), rb.trim()))?;
    if actual.abs_diff(target_uw) > 1_000_000 {
        return Err(format!(
            "readback mismatch on {}: wrote {target_uw} uW, got {actual} uW",
            path.display()
        ));
    }
    Ok(())
}

pub fn apply_rapl(pl1_w: u64, pl2_w: u64) -> Result<(u64, u64), String> {
    let eff_pl1 = pl1_w.clamp(6, 15);
    let eff_pl2 = pl2_w.clamp(eff_pl1, 15);
    let pl1_uw = eff_pl1 * 1_000_000;
    let pl2_uw = eff_pl2 * 1_000_000;
    let mut pl1_written = 0usize;
    let mut pl2_written = 0usize;
    for dir in RAPL_PATHS {
        let p0 = Path::new(dir).join("constraint_0_power_limit_uw");
        let p1 = Path::new(dir).join("constraint_1_power_limit_uw");
        if p0.exists() {
            write_and_verify_rapl_node(&p0, pl1_uw)?;
            pl1_written += 1;
        }
        if p1.exists() {
            write_and_verify_rapl_node(&p1, pl2_uw)?;
            pl2_written += 1;
        }
    }
    if pl1_written == 0 || pl2_written == 0 {
        return Err(format!(
            "incomplete intel-rapl powercap sysfs nodes (pl1={pl1_written}, pl2={pl2_written})"
        ));
    }
    Ok((eff_pl1, eff_pl2))
}

fn parse_rapl_udev_rules(txt: &str) -> Option<(u64, u64)> {
    let mut pl1 = None;
    let mut pl2 = None;
    for raw in txt.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(i) = line.find("constraint_0_power_limit_uw}=\"")
            && let Some((num, _)) = line[i + "constraint_0_power_limit_uw}=\"".len()..].split_once('"')
            && let Ok(uw) = num.parse::<u64>()
        {
            pl1 = Some(uw / 1_000_000);
        }
        if let Some(i) = line.find("constraint_1_power_limit_uw}=\"")
            && let Some((num, _)) = line[i + "constraint_1_power_limit_uw}=\"".len()..].split_once('"')
            && let Ok(uw) = num.parse::<u64>()
        {
            pl2 = Some(uw / 1_000_000);
        }
    }
    match (pl1, pl2) {
        (Some(a), Some(b)) => Some((a, b)),
        _ => None,
    }
}

fn read_configured_rapl() -> (u64, u64) {
    match fs::read_to_string(RULES_PATH) {
        Ok(txt) => match parse_rapl_udev_rules(&txt) {
            Some(pair) => pair,
            None => {
                eprintln!("hp250g6-hw-tune: WARN failed to parse PL1/PL2 from {RULES_PATH}; using fallback 15/15W");
                (15, 15)
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => (15, 15),
        Err(e) => {
            eprintln!("hp250g6-hw-tune: WARN failed to read {RULES_PATH}: {e}; using fallback 15/15W");
            (15, 15)
        }
    }
}

struct IrqRule {
    label: &'static str,
    pci_hint: Option<&'static str>,
    dev_token: &'static str,
    cpu: u8,
}

// Pentium N4200 (4 physical Goldmont cores, no HT):
// isolate heavy AHCI (CPU0) and AC 3168 iwlwifi (CPU3) from audio+i8042 (CPU1) and i915+xHCI (CPU2).
const IRQ_RULES: &[IrqRule] = &[
    IrqRule { label: "ahci", pci_hint: Some("0000:00:12.0"), dev_token: "ahci[0000:00:12.0]", cpu: 0 },
    IrqRule { label: "snd_hda_intel:card0", pci_hint: Some("0000:00:0e.0"), dev_token: "snd_hda_intel:card0", cpu: 1 },
    IrqRule { label: "i8042", pci_hint: None, dev_token: "i8042", cpu: 1 },
    IrqRule { label: "i915", pci_hint: Some("0000:00:02.0"), dev_token: "i915", cpu: 2 },
    IrqRule { label: "xhci-pch", pci_hint: Some("0000:00:15.0"), dev_token: "xhci_hcd", cpu: 2 },
    IrqRule { label: "iwlwifi", pci_hint: Some("0000:01:00.0"), dev_token: "iwlwifi", cpu: 3 },
];

pub fn match_irq_targets(proc_interrupts: &str) -> Vec<(u32, &'static str, u8)> {
    let mut out = Vec::new();
    for line in proc_interrupts.lines() {
        let Some((irq_part, rest)) = line.split_once(':') else {
            continue;
        };
        let Ok(irq) = irq_part.trim().parse::<u32>() else {
            continue;
        };
        for rule in IRQ_RULES {
            if let Some(pci) = rule.pci_hint
                && !rest.contains(pci)
            {
                continue;
            }
            let has_dev = rest
                .split(|c: char| c.is_whitespace() || c == ',')
                .any(|tok| tok == rule.dev_token);
            if has_dev {
                out.push((irq, rule.label, rule.cpu));
                break;
            }
        }
    }
    out
}

pub fn apply_irq_affinity() -> Result<Vec<(u32, &'static str, u8)>, String> {
    let txt = fs::read_to_string("/proc/interrupts")
        .map_err(|e| format!("read /proc/interrupts: {e}"))?;
    let targets = match_irq_targets(&txt);
    let n_targets = targets.len();
    let mut applied = Vec::new();
    for (irq, label, cpu) in targets {
        let path = format!("/proc/irq/{irq}/smp_affinity_list");
        match fs::write(&path, format!("{cpu}\n")) {
            Ok(()) => applied.push((irq, label, cpu)),
            Err(e) => eprintln!("hp250g6-hw-tune irq: skip IRQ {irq} ({label} -> CPU{cpu}): {e}"),
        }
    }
    if n_targets > 0 && applied.is_empty() {
        return Err("failed to apply any IRQ affinity rules (need root)".into());
    }
    Ok(applied)
}

fn print_irq_rows(rows: &[(u32, &'static str, u8)]) {
    for (irq, label, cpu) in rows {
        println!("IRQ {irq} ({label}) -> CPU{cpu}");
    }
}

pub fn run(args: &[String]) -> i32 {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("all");
    match sub {
        "status" | "read" => {
            let p0 = Path::new(RAPL_PATHS[0]).join("constraint_0_power_limit_uw");
            let p1 = Path::new(RAPL_PATHS[0]).join("constraint_1_power_limit_uw");
            let pl1 = fs::read_to_string(p0).unwrap_or_else(|_| "?".into());
            let pl2 = fs::read_to_string(p1).unwrap_or_else(|_| "?".into());
            println!("RAPL PL1={} uW PL2={} uW", pl1.trim(), pl2.trim());
            if let Ok(txt) = fs::read_to_string("/proc/interrupts") {
                for (irq, label, cpu) in match_irq_targets(&txt) {
                    let cur = fs::read_to_string(format!("/proc/irq/{irq}/effective_affinity_list"))
                        .unwrap_or_else(|_| "?".into());
                    println!("IRQ {irq} ({label}): cur={} want={cpu}", cur.trim());
                }
            }
            0
        }
        "rapl" => {
            let (def1, def2) = read_configured_rapl();
            let pl1 = match args.get(1) {
                Some(s) => match s.parse::<u64>() {
                    Ok(v) => v,
                    Err(_) => {
                        eprintln!("hp250g6-hw-tune rapl: invalid PL1 '{s}'");
                        return 2;
                    }
                },
                None => def1,
            };
            let pl2 = match args.get(2) {
                Some(s) => match s.parse::<u64>() {
                    Ok(v) => v,
                    Err(_) => {
                        eprintln!("hp250g6-hw-tune rapl: invalid PL2 '{s}'");
                        return 2;
                    }
                },
                None => def2,
            };
            match apply_rapl(pl1, pl2) {
                Ok((eff1, eff2)) => {
                    println!("RAPL applied: PL1={eff1}W PL2={eff2}W");
                    0
                }
                Err(e) => {
                    eprintln!("hp250g6-hw-tune rapl: {e}");
                    1
                }
            }
        }
        "irq" => match apply_irq_affinity() {
            Ok(rows) => {
                print_irq_rows(&rows);
                0
            }
            Err(e) => {
                eprintln!("hp250g6-hw-tune irq: {e}");
                1
            }
        },
        "all" | "boot" | "resume" => {
            let mut rc = 0;
            let (pl1, pl2) = read_configured_rapl();
            match apply_rapl(pl1, pl2) {
                Ok((eff1, eff2)) => println!("RAPL applied: PL1={eff1}W PL2={eff2}W"),
                Err(e) => {
                    eprintln!("hp250g6-hw-tune rapl: {e}");
                    rc = 1;
                }
            }
            match apply_irq_affinity() {
                Ok(rows) => print_irq_rows(&rows),
                Err(e) => eprintln!("hp250g6-hw-tune irq: {e}"),
            }
            rc
        }
        _ => {
            eprintln!("Usage: hp250g6-hw-tune {{status|rapl [pl1] [pl2]|irq|all}}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rapl_udev_rules_hp250g6() {
        let rules = "ACTION==\"add|change\", ATTR{constraint_0_power_limit_uw}=\"15000000\", ATTR{constraint_1_power_limit_uw}=\"15000000\"\n";
        assert_eq!(parse_rapl_udev_rules(rules), Some((15, 15)));
        assert_eq!(parse_rapl_udev_rules("# comment only\n"), None);
    }

    #[test]
    fn matches_hp250g6_irq_affinity_rules() {
        let sample = "\
   1:          0          0         60          0  IO-APIC                 1-edge      i8042
  12:          0        188          0          0  IO-APIC                12-edge      i8042
  20:       3468          0          0          0  IO-APIC                20-fasteoi   i801_smbus
 121:      12991          0          0          0  PCI-MSI-0000:00:12.0    0-edge      ahci[0000:00:12.0]
 123:          0          0        570          0  PCI-MSI-0000:00:15.0    0-edge      xhci_hcd
 125:          0          0          0      13317  PCI-MSI-0000:01:00.0    0-edge      iwlwifi
 127:       4244          0          0          0  PCI-MSI-0000:00:02.0    0-edge      i915
 132:          0        520          0          0  PCI-MSI-0000:00:0e.0    0-edge      snd_hda_intel:card0
";
        let got = match_irq_targets(sample);
        assert_eq!(
            got,
            vec![
                (1, "i8042", 1),
                (12, "i8042", 1),
                (121, "ahci", 0),
                (123, "xhci-pch", 2),
                (125, "iwlwifi", 3),
                (127, "i915", 2),
                (132, "snd_hda_intel:card0", 1),
            ]
        );
    }
}
