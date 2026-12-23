//! 列幅最適化: measure → Z3 solve → compile 検証 → PDF 反例で response 精密化の反復。

use crate::allocate::{self, AllocateConfig, AllocatePlan};
use crate::colspec::{ColSpec, DEFAULT_INNER_WIDTH_PC};
use crate::compile::{compile_final_pdf, compile_table_body_quiet, default_texinputs_for_tex};
use crate::extract::{read_tables_from_file, select_table};
use crate::objective::{self, ObjectiveBreakdown};
use crate::observe::observe_pdf;
use crate::response_model::{extract_pdf_samples, ResponseModel};
use crate::score::{analyze, load_weights};
use crate::solve::{self, WidthSolution};
use crate::types::{PenaltyBreakdown, TableMetrics, TableReport};
use anyhow::{Context, Result};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// 1 反復あたり compile する Z3 候補の上限（layout 同値類代表のあと、解析優先順の先頭から）。
const MAX_COMPILES_PER_ITER: usize = 16;

fn progress(args: std::fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr(), "{args}");
    let _ = io::stderr().flush();
}

#[derive(Debug, Clone)]
pub struct OptimizeConfig {
    pub max_iter: usize,
    pub tol: f64,
    pub w_min: f64,
    pub quiet: bool,
}

impl Default for OptimizeConfig {
    fn default() -> Self {
        Self {
            max_iter: 12,
            tol: 0.01,
            w_min: 0.5,
            quiet: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OptimizeResult {
    pub initial: PenaltyBreakdown,
    pub final_penalty: PenaltyBreakdown,
    pub colspec: String,
    pub pareto_colspecs: Vec<String>,
    pub iterations: usize,
    pub improved: bool,
    pub acceptable: bool,
    pub infeasible: bool,
}

#[derive(Debug, Clone)]
struct EvaluatedCandidate {
    colspec: ColSpec,
    report: TableReport,
    objective: ObjectiveBreakdown,
}

pub fn run(
    preamble: &Path,
    table_body: &str,
    initial_colspec: &str,
    out_colspec: &Path,
    out_pdf: Option<&Path>,
    work_dir: &Path,
    texinputs: Option<&Path>,
    weights_path: Option<&Path>,
    config: &OptimizeConfig,
) -> Result<OptimizeResult> {
    fs::create_dir_all(work_dir)?;
    let weights = load_weights(weights_path)?;
    let raw_colspec = initial_colspec.to_string();
    let mut colspec_template = ColSpec::parse(initial_colspec)?;
    colspec_template.normalize_to_p_pc(DEFAULT_INNER_WIDTH_PC)?;
    let expected_cols = colspec_template.len();
    let alloc_cfg = AllocateConfig {
        w_min_pc: config.w_min,
    };

    let measure_pdf = work_dir.join("_measure.pdf");
    let report = evaluate_colspec(
        preamble,
        table_body,
        &colspec_template.format(),
        &measure_pdf,
        texinputs,
        expected_cols,
        &weights,
        config.quiet,
        true,
    )?;
    let initial_pdf = work_dir.join("initial.pdf");
    fs::copy(&measure_pdf, &initial_pdf)
        .with_context(|| format!("save initial PDF {}", initial_pdf.display()))?;
    let initial = report.penalty.clone();
    let initial_obj = objective::from_metrics(&report.metrics);
    let baseline_obj = initial_obj.clone();
    let initial_report = report.clone();
    let base_metrics = report.metrics.clone();
    log_optimized_reference(work_dir, expected_cols, &weights, config.quiet);

    if !config.quiet {
        eprintln!(
            "initial P={:.2} col_excess={:.1} extra_lines={:.0} inter_imb={:.0} intra={:.2}",
            initial.total,
            initial.column_excess,
            initial_obj.extra_lines,
            initial_obj.inter_line_imbalance,
            initial_obj.intra_line_imbalance
        );
    }

    let mut latest_metrics = report.metrics.clone();
    let mut latest_report = report;
    let mut latest_colspec = colspec_template.clone();
    let mut response_model = ResponseModel::default();
    let initial_widths = colspec_template.width_values()?;
    response_model.add_samples(extract_pdf_samples(&initial_widths, &base_metrics, &[]));
    let mut nogood_widths: Vec<Vec<f64>> = Vec::new();
    let mut width_cuts: Vec<objective::WidthCut> = Vec::new();
    let mut iterations = 0usize;
    let mut infeasible = false;
    let mut evaluated: HashMap<String, EvaluatedCandidate> = HashMap::new();
    let mut verified: Vec<EvaluatedCandidate> = Vec::new();
    let mut pareto = Vec::new();

    let (initial_hard_report, initial_hard_colspec) =
        if raw_colspec.trim() == colspec_template.format().trim() {
            (initial_report.clone(), colspec_template.clone())
        } else {
            let raw_parsed = ColSpec::parse(&raw_colspec)?;
            let hard_report = evaluate_colspec(
                preamble,
                table_body,
                &raw_colspec,
                &work_dir.join("initial_raw.pdf"),
                texinputs,
                expected_cols,
                &weights,
                config.quiet,
                false,
            )?;
            (hard_report, raw_parsed)
        };
    let initial_hard_obj = objective::from_metrics(&initial_hard_report.metrics);
    let initial_plan = allocate::build_plan(
        initial_hard_colspec.clone(),
        &initial_hard_report.metrics,
        &initial_hard_report,
        &alloc_cfg,
    )?;
    let initial_hard_ok =
        !initial_hard_obj.pdf_hard_violated(&initial_plan.pt_per_pc_col, config.tol);
    // 硬い制約を満たすだけでは最適ではない。初期状態は合格候補として残し、探索は常に行う。
    if initial_hard_ok {
        verified.push(EvaluatedCandidate {
            colspec: initial_hard_colspec,
            report: initial_hard_report,
            objective: initial_hard_obj,
        });
    }

    {
        for iter in 0..config.max_iter {
        let plan = allocate::build_plan(
            latest_colspec.clone(),
            &latest_metrics,
            &latest_report,
            &alloc_cfg,
        )?;

        progress(format_args!(
            "iter {iter}: solve… samples={} nogood={} cuts={}",
            response_model
                .cells
                .values()
                .map(|v| v.len())
                .sum::<usize>(),
            nogood_widths.len(),
            width_cuts.len(),
        ));
        if !config.quiet {
            eprintln!(
                "iter {iter}: W_in={:.2} W_max={:.2} sum_L={:.2} samples={} nogood={} infeasible={}",
                plan.w_in_pc,
                plan.w_max_pc,
                plan.sum_lower_pc,
                response_model
                    .cells
                    .values()
                    .map(|v| v.len())
                    .sum::<usize>(),
                nogood_widths.len(),
                plan.infeasible
            );
        }

        let solutions = solve_iteration(
            &base_metrics,
            &response_model,
            &plan,
            &latest_colspec,
            &latest_report,
            &nogood_widths,
            &width_cuts,
            config.w_min,
        )?;
        if solutions.is_empty() {
            progress(format_args!("iter {iter}: Z3 returned no solution"));
            // PDFでハード通過済みがあればそれを採用する。Z3が空でも捨てない。
            break;
        }
        progress(format_args!(
            "iter {iter}: Z3 solutions={}",
            solutions.len()
        ));

        let total_candidates = solutions.len();
        if total_candidates > MAX_COMPILES_PER_ITER {
            progress(format_args!(
                "候補 {} 件中 {} 件を compile",
                total_candidates,
                MAX_COMPILES_PER_ITER
            ));
        }
        let compile_candidates = &solutions[..total_candidates.min(MAX_COMPILES_PER_ITER)];

        let mut refined = false;
        let mut stalled_mismatch = false;
        let mut found_hard_soft_match = false;
        for (candidate_index, solution) in compile_candidates.iter().enumerate() {
            let key = allocate::width_key(&solution.widths_pc);
            if !config.quiet {
                log_z3_solution(iter, solution, &plan);
            }
            let candidate = if let Some(candidate) = evaluated.get(&key) {
                candidate.clone()
            } else {
                progress(format_args!(
                    "iter {iter}: compile candidate {candidate_index}/{}",
                    compile_candidates.len()
                ));
                let candidate_colspec = apply_solution(&colspec_template, solution)?;
                let candidate_pdf =
                    work_dir.join(format!("candidate-iter{iter}-{candidate_index}.pdf"));
                let candidate_report = match evaluate_colspec(
                    preamble,
                    table_body,
                    &candidate_colspec.format(),
                    &candidate_pdf,
                    texinputs,
                    expected_cols,
                    &weights,
                    config.quiet,
                    true,
                ) {
                    Ok(report) => report,
                    Err(error) => {
                        iterations += 1;
                        progress(format_args!(
                            "iter {iter}: candidate [{key}] rejected: {error}"
                        ));
                        nogood_widths.push(solution.widths_pc.clone());
                        refined = true;
                        break;
                    }
                };
                let candidate = EvaluatedCandidate {
                    objective: objective::from_metrics(&candidate_report.metrics),
                    colspec: candidate_colspec,
                    report: candidate_report,
                };
                evaluated.insert(key, candidate.clone());
                candidate
            };
            iterations += 1;
            let hard_ok = !candidate
                .objective
                .pdf_hard_violated(&plan.pt_per_pc_col, config.tol);
            let response_matches = analytic_response_matches(
                &solution.analytic,
                &candidate.objective,
            );
            progress(format_args!(
                "iter {iter}: candidate {candidate_index} hard_ok={hard_ok} soft_match={response_matches} col_ex={:.2}",
                candidate.objective.column_excess
            ));
            if !config.quiet {
                log_predicted_vs_observed(
                    iter,
                    &solution.analytic,
                    &candidate.objective,
                    &plan.pt_per_pc_col,
                );
                log_iter_columns(
                    iter,
                    &candidate.report.metrics,
                    &solution.widths_pc,
                    &plan,
                    &candidate.objective,
                );
            }
            if hard_ok {
                let colspec_key = candidate.colspec.format();
                if !verified.iter().any(|c| c.colspec.format() == colspec_key) {
                    verified.push(candidate.clone());
                }
                if response_matches {
                    found_hard_soft_match = true;
                    break;
                }
                let changed = response_model.add_samples(extract_pdf_samples(
                    &solution.widths_pc,
                    &candidate.report.metrics,
                    &plan.pt_per_pc_col,
                ));
                if changed > 0 {
                    refined = true;
                }
                continue;
            }
            let changed = response_model.add_samples(extract_pdf_samples(
                &solution.widths_pc,
                &candidate.report.metrics,
                &plan.pt_per_pc_col,
            ));
            latest_metrics = candidate.report.metrics.clone();
            latest_report = candidate.report.clone();
            latest_colspec = candidate.colspec.clone();
            if changed > 0 {
                refined = true;
            } else {
                stalled_mismatch = true;
            }
            let new_cuts = objective::monotonic_width_cuts_from_pdf(
                &solution.widths_pc,
                &candidate.objective,
                &candidate.report.metrics,
                &plan.pt_per_pc_col,
                config.tol,
            );
            if new_cuts.is_empty() {
                if !nogood_widths
                    .iter()
                    .any(|w| allocate::width_key(w) == allocate::width_key(&solution.widths_pc))
                {
                    nogood_widths.push(solution.widths_pc.clone());
                    refined = true;
                }
            } else {
                let merged = objective::merge_width_cuts(
                    width_cuts
                        .iter()
                        .cloned()
                        .chain(new_cuts.into_iter())
                        .collect(),
                );
                if merged != width_cuts {
                    width_cuts = merged;
                    refined = true;
                }
            }
            if refined || stalled_mismatch {
                break;
            }
        }
        if found_hard_soft_match {
            pareto = pareto_front(verified.clone(), config.tol);
            break;
        }
        // 硬い制約を満たす候補があっても、解析予測と実測がずれて応答モデルが更新されたなら、
        // 予測が直った状態で再探索する。ずれが残ったまま最初の合格候補で止めない。
        if refined && iter + 1 < config.max_iter {
            continue;
        }
        if !verified.is_empty() {
            pareto = pareto_front(verified.clone(), config.tol);
            break;
        }
        if !pareto.is_empty() {
            break;
        }
        if stalled_mismatch {
            if verified.is_empty() {
                infeasible = true;
            }
            break;
        }
        }
    }

    if pareto.is_empty() && !verified.is_empty() {
        pareto = pareto_front(verified, config.tol);
    }
    if pareto.is_empty() {
        if let Some(best) = pick_best_evaluated(
            &evaluated,
            &baseline_obj,
            &initial_report,
            &colspec_template,
        ) {
            let scales = allocate::build_plan(
                best.colspec.clone(),
                &best.report.metrics,
                &best.report,
                &alloc_cfg,
            )
            .map(|p| p.pt_per_pc_col.clone())
            .unwrap_or_else(|_| vec![1.0; expected_cols]);
            infeasible = best.objective.pdf_hard_violated(&scales, config.tol);
            pareto.push(best);
        } else {
            infeasible = true;
            pareto.push(EvaluatedCandidate {
                colspec: colspec_template.clone(),
                report: initial_report.clone(),
                objective: baseline_obj.clone(),
            });
        }
    }
    let baseline_colspec_str = colspec_template.format();
    let baseline_real_pdf = work_dir.join("real-baseline.pdf");
    let (_baseline_real_colspec, baseline_kind, baseline_real_report) =
        match evaluate_colspec(
            preamble,
            table_body,
            &raw_colspec,
            &baseline_real_pdf,
            texinputs,
            expected_cols,
            &weights,
            config.quiet,
            false,
        ) {
            Ok(report) => (raw_colspec.clone(), RealBaselineKind::Raw, report),
            Err(_) => {
                let report = evaluate_colspec(
                    preamble,
                    table_body,
                    &baseline_colspec_str,
                    &baseline_real_pdf,
                    texinputs,
                    expected_cols,
                    &weights,
                    config.quiet,
                    false,
                )?;
                (
                    baseline_colspec_str.clone(),
                    RealBaselineKind::Normalized,
                    report,
                )
            }
        };
    let baseline_real_obj = objective::from_metrics(&baseline_real_report.metrics);

    let mut real_candidates: Vec<ObjectiveBreakdown> = Vec::new();
    let mut real_colspecs: Vec<String> = Vec::new();
    let mut real_reports: Vec<TableReport> = Vec::new();
    let mut pareto_measure: Vec<EvaluatedCandidate> = pareto.clone();
    let gen_base = pareto
        .iter()
        .max_by(|a, b| {
            let wa = a
                .colspec
                .width_values()
                .ok()
                .and_then(|w| w.get(1).copied())
                .unwrap_or(0.0);
            let wb = b
                .colspec
                .width_values()
                .ok()
                .and_then(|w| w.get(1).copied())
                .unwrap_or(0.0);
            wa.partial_cmp(&wb).unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|c| (c.colspec.clone(), c.report.clone()))
        .unwrap_or_else(|| {
            (
                colspec_template.clone(),
                baseline_real_report.clone(),
            )
        });
    let gen_colspec = gen_base.0.clone();
    if let Ok(plan_gen) = allocate::build_plan(
        gen_colspec.clone(),
        &gen_base.1.metrics,
        &gen_base.1,
        &alloc_cfg,
    ) {
        if !config.quiet {
            eprintln!(
                "wrap candidate: base={} w_max={:.2} lower={:?}",
                gen_colspec.format(),
                plan_gen.w_max_pc,
                plan_gen.lower_bounds_pc
            );
        }
        if let Some(w) = allocate::unnecessary_wrap_width_candidate(
            &plan_gen,
            &gen_base.1.metrics,
            &gen_base.1,
            &alloc_cfg,
            &gen_colspec.width_values().unwrap_or_default(),
            None,
        ) {
            let mut cs = gen_colspec.clone();
            if cs.set_width_values(&w).is_ok() {
                let formatted = cs.format();
                if !pareto_measure
                    .iter()
                    .any(|c| c.colspec.format() == formatted)
                {
                    pareto_measure.push(EvaluatedCandidate {
                        objective: objective::from_metrics(&gen_base.1.metrics),
                        colspec: cs,
                        report: gen_base.1.clone(),
                    });
                }
            }
        }
    }
    pareto_measure.sort_by(|a, b| a.colspec.format().cmp(&b.colspec.format()));
    for (i, candidate) in pareto_measure.iter().enumerate() {
        let pdf_path = work_dir.join(format!("real-candidate-{i}.pdf"));
        let report = match evaluate_colspec(
            preamble,
            table_body,
            &candidate.colspec.format(),
            &pdf_path,
            texinputs,
            expected_cols,
            &weights,
            config.quiet,
            false,
        ) {
            Ok(report) => report,
            Err(error) => {
                // 組版・計測できない候補は、その候補だけを捨てる。
                progress(format_args!(
                    "real candidate {i} rejected: {error}"
                ));
                continue;
            }
        };
        real_candidates.push(objective::from_metrics(&report.metrics));
        real_colspecs.push(candidate.colspec.format());
        real_reports.push(report);
    }

    log_real_candidate_grid(
        &baseline_real_obj,
        &real_candidates,
        &real_colspecs,
        config.tol,
        config.quiet,
    );
    let choice = choose_real_best(
        &baseline_real_obj,
        &real_candidates,
        config.tol,
        &real_colspecs,
    );
    let (final_colspec, final_penalty, chosen_real_obj, improved) = match choice {
        Some(i) => (
            real_colspecs[i].clone(),
            real_reports[i].penalty.clone(),
            real_candidates[i].clone(),
            true,
        ),
        None => (
            resolve_output_colspec(
                None,
                &real_colspecs,
                &raw_colspec,
                &baseline_colspec_str,
                baseline_kind,
            ),
            baseline_real_report.penalty.clone(),
            baseline_real_obj.clone(),
            false,
        ),
    };

    log_real_layout_choice(
        &baseline_real_obj,
        choice.map(|i| &real_candidates[i]),
        baseline_kind,
        config.quiet,
    );

    let baseline_output = resolve_output_colspec(
        None,
        &real_colspecs,
        &raw_colspec,
        &baseline_colspec_str,
        baseline_kind,
    );
    let pareto_colspecs: Vec<String> = if improved {
        pareto_measure
            .iter()
            .map(|c| c.colspec.format())
            .collect()
    } else {
        vec![baseline_output]
    };
    fs::write(out_colspec, format!("{final_colspec}\n"))?;

    if let Some(out_pdf) = out_pdf {
        compile_final_pdf(
            preamble,
            table_body,
            &final_colspec,
            &work_dir.join("final"),
            out_pdf,
            texinputs,
        )
        .context("write final PDF")?;
    }

    let acceptable = real_hard_ok(&chosen_real_obj, config.tol);

    Ok(OptimizeResult {
        initial,
        final_penalty,
        colspec: final_colspec,
        pareto_colspecs,
        iterations,
        improved,
        acceptable,
        infeasible,
    })
}

fn real_hard_ok(o: &ObjectiveBreakdown, tol: f64) -> bool {
    o.overflow <= tol && o.page <= tol
}

fn cmp_f64_tol(a: f64, b: f64, tol: f64) -> Ordering {
    if (a - b).abs() <= tol {
        Ordering::Equal
    } else if a < b {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

fn real_layout_lex_cmp(a: &ObjectiveBreakdown, b: &ObjectiveBreakdown, tol: f64) -> Ordering {
    for (x, y) in [
        (a.one_char_lines, b.one_char_lines),
        (a.tracking_pt, b.tracking_pt),
        (a.split_expr_breaks, b.split_expr_breaks),
        (a.table_height_lines, b.table_height_lines),
        (a.extra_lines, b.extra_lines),
        (a.inter_line_imbalance, b.inter_line_imbalance),
        (a.column_excess, b.column_excess),
    ] {
        let ord = cmp_f64_tol(x, y, tol);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

fn real_soft_metrics(o: &ObjectiveBreakdown) -> [f64; 6] {
    [
        o.one_char_lines,
        o.tracking_pt,
        o.split_expr_breaks,
        o.table_height_lines,
        o.extra_lines,
        o.inter_line_imbalance,
    ]
}

/// `a` が `b` を実組版の六軸で Pareto 優越するとき true（各軸で tol 付きに劣らず、一軸以上で厳密に優れる）。
fn pareto_dominates_real(a: &ObjectiveBreakdown, b: &ObjectiveBreakdown, tol: f64) -> bool {
    let mut any_less = false;
    for (x, y) in real_soft_metrics(a).into_iter().zip(real_soft_metrics(b)) {
        match cmp_f64_tol(x, y, tol) {
            Ordering::Greater => return false,
            Ordering::Less => any_less = true,
            Ordering::Equal => {}
        }
    }
    any_less
}

fn real_beats_baseline(
    candidate: &ObjectiveBreakdown,
    baseline: &ObjectiveBreakdown,
    tol: f64,
) -> bool {
    let cand_hard = real_hard_ok(candidate, tol);
    let base_hard = real_hard_ok(baseline, tol);
    if base_hard && !cand_hard {
        return false;
    }
    if !base_hard && cand_hard {
        return true;
    }
    pareto_dominates_real(candidate, baseline, tol)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealBaselineKind {
    Raw,
    Normalized,
}

/// 実組版比較の結果、出力する colspec 文字列を決める（候補採用時は候補、baseline 維持時は raw または正規化版）。
pub fn resolve_output_colspec(
    choice: Option<usize>,
    candidate_colspecs: &[String],
    raw_colspec: &str,
    normalized_colspec: &str,
    baseline_kind: RealBaselineKind,
) -> String {
    match choice {
        Some(i) => candidate_colspecs[i].clone(),
        None => match baseline_kind {
            RealBaselineKind::Raw => raw_colspec.to_string(),
            RealBaselineKind::Normalized => normalized_colspec.to_string(),
        },
    }
}

/// 実組版計測での最終候補選択。`None` は baseline 維持。
pub fn choose_real_best(
    baseline: &ObjectiveBreakdown,
    candidates: &[ObjectiveBreakdown],
    tol: f64,
    colspec_keys: &[String],
) -> Option<usize> {
    assert_eq!(candidates.len(), colspec_keys.len());
    let beating: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| real_beats_baseline(c, baseline, tol))
        .map(|(i, _)| i)
        .collect();
    if beating.is_empty() {
        return None;
    }
    let non_dominated: Vec<usize> = beating
        .iter()
        .copied()
        .filter(|&i| {
            !beating.iter().any(|&j| {
                i != j && pareto_dominates_real(&candidates[j], &candidates[i], tol)
            })
        })
        .collect();
    let mut best: Option<usize> = None;
    for i in non_dominated {
        match best {
            None => best = Some(i),
            Some(j) => {
                let ord = real_layout_lex_cmp(&candidates[i], &candidates[j], tol);
                if ord == Ordering::Less {
                    best = Some(i);
                } else if ord == Ordering::Equal && colspec_keys[i] < colspec_keys[j] {
                    best = Some(i);
                }
            }
        }
    }
    best
}

fn log_real_candidate_grid(
    baseline: &ObjectiveBreakdown,
    candidates: &[ObjectiveBreakdown],
    colspec_keys: &[String],
    tol: f64,
    quiet: bool,
) {
    if quiet {
        return;
    }
    assert_eq!(candidates.len(), colspec_keys.len());
    for (i, (o, key)) in candidates.iter().zip(colspec_keys).enumerate() {
        let beats = real_beats_baseline(o, baseline, tol);
        let dominated = candidates.iter().enumerate().any(|(j, other)| {
            i != j && real_beats_baseline(other, baseline, tol) && pareto_dominates_real(other, o, tol)
        });
        eprintln!(
            "real candidate[{i}]: colspec={key} one_char={:.0} tracking_pt={:.1} height_lines={:.0} extra={:.0} inter_imb={:.0} overflow={:.2} beats_baseline={beats:?} pareto_dominated={dominated:?}",
            o.one_char_lines,
            o.tracking_pt,
            o.table_height_lines,
            o.extra_lines,
            o.inter_line_imbalance,
            o.overflow,
        );
    }
}

fn log_real_layout_choice(
    baseline: &ObjectiveBreakdown,
    chosen: Option<&ObjectiveBreakdown>,
    baseline_kind: RealBaselineKind,
    quiet: bool,
) {
    if quiet {
        return;
    }
    let baseline_tag = match baseline_kind {
        RealBaselineKind::Raw => "raw",
        RealBaselineKind::Normalized => "normalized",
    };
    let fmt = |label: &str, o: &ObjectiveBreakdown| {
        let line = format!(
            "real {label}: one_char={:.0} tracking_pt={:.1} height_lines={:.0} extra={:.0} inter_imb={:.0} overflow={:.2}",
            o.one_char_lines,
            o.tracking_pt,
            o.table_height_lines,
            o.extra_lines,
            o.inter_line_imbalance,
            o.overflow,
        );
        eprintln!("{line}");
    };
    fmt(&format!("baseline baseline={baseline_tag}"), baseline);
    if let Some(o) = chosen {
        fmt("chosen", o);
    } else {
        eprintln!("real chosen: baseline (no strictly better candidate)");
    }
}

fn analytic_response_matches(analytic: &ObjectiveBreakdown, pdf: &ObjectiveBreakdown) -> bool {
    let pred = objective::soft_vector(analytic);
    let obs = objective::soft_vector(pdf);
    if pred != obs {
        return false;
    }
    (analytic.intra_line_imbalance - pdf.intra_line_imbalance).abs() <= 1.0
}

fn objective_rank(o: &ObjectiveBreakdown) -> (u64, u64, u64, u64, u64, u64) {
    let soft = objective::soft_vector(o);
    (
        soft.0,
        soft.1,
        soft.2,
        soft.3,
        (o.intra_line_imbalance * 1000.0).round() as u64,
        (o.column_excess * 100.0).round().max(0.0) as u64,
    )
}

fn pick_best_evaluated(
    evaluated: &HashMap<String, EvaluatedCandidate>,
    baseline_obj: &ObjectiveBreakdown,
    initial_report: &TableReport,
    colspec_template: &ColSpec,
) -> Option<EvaluatedCandidate> {
    let mut best: Option<EvaluatedCandidate> = None;
    let mut best_rank = objective_rank(baseline_obj);
    for candidate in evaluated.values() {
        let rank = objective_rank(&candidate.objective);
        if rank < best_rank {
            best_rank = rank;
            best = Some(candidate.clone());
        }
    }
    if best.is_some() {
        return best;
    }
    Some(EvaluatedCandidate {
        colspec: colspec_template.clone(),
        report: initial_report.clone(),
        objective: baseline_obj.clone(),
    })
}

/// 硬い制約を満たした候補から、実組版の比較に使う六軸（一字行・tracking・式の途中の切れ目・総行数・余分な行・行バランス）で
/// 優越されない候補だけを残す。最終選択の軸と同じ軸で絞るので、tracking など
/// 解析側が持たない軸で優れる候補を落とさない。
fn pareto_front(candidates: Vec<EvaluatedCandidate>, tol: f64) -> Vec<EvaluatedCandidate> {
    // 六軸がすべて同じ候補は、最終選択の七番目の軸（列の余り）が小さい方だけを残す。
    let tied = |a: &ObjectiveBreakdown, b: &ObjectiveBreakdown| {
        real_soft_metrics(a)
            .into_iter()
            .zip(real_soft_metrics(b))
            .all(|(x, y)| cmp_f64_tol(x, y, tol) == Ordering::Equal)
    };
    let better = |a: &ObjectiveBreakdown, b: &ObjectiveBreakdown| {
        pareto_dominates_real(a, b, tol)
            || (tied(a, b) && cmp_f64_tol(a.column_excess, b.column_excess, tol) != Ordering::Greater)
    };
    let mut kept = Vec::new();
    for candidate in candidates {
        if kept
            .iter()
            .any(|other: &EvaluatedCandidate| better(&other.objective, &candidate.objective))
        {
            continue;
        }
        kept.retain(|other: &EvaluatedCandidate| {
            !better(&candidate.objective, &other.objective)
        });
        kept.push(candidate);
    }
    let mut seen = HashSet::new();
    kept.retain(|c| seen.insert(c.colspec.format()));
    kept
}

fn log_optimized_reference(
    work_dir: &Path,
    expected_cols: usize,
    weights: &crate::types::PenaltyWeights,
    quiet: bool,
) {
    if quiet {
        return;
    }
    let Some(parent) = work_dir.parent() else {
        return;
    };
    let opt_pdf = parent.join("optimized.pdf");
    if !opt_pdf.is_file() {
        return;
    }
    if let Ok(metrics) = observe_pdf(&opt_pdf, 0, Some(0), Some(expected_cols)) {
        if let Some(m) = metrics.into_iter().next() {
            let obj = objective::from_metrics(&m);
            let rep = analyze(&m, weights);
            eprintln!(
                "reference optimized: P={:.2} primary={:?} pareto={:?} col_ex={:.2}",
                rep.penalty.total,
                objective::primary_key(&obj),
                objective::pareto_key(&obj),
                obj.column_excess,
            );
        }
    }
}

fn log_predicted_vs_observed(
    iter: usize,
    analytic: &ObjectiveBreakdown,
    pdf: &ObjectiveBreakdown,
    pt_per_pc_col: &[f64],
) {
    let pred = objective::soft_vector(analytic);
    let obs = objective::soft_vector(pdf);
    eprintln!(
        "iter {iter}: pred col_ex={:.2} 1char={} height={} extra={} inter={} intra={:.2}",
        analytic.column_excess,
        pred.0,
        pred.1,
        pred.2,
        pred.3,
        analytic.intra_line_imbalance,
    );
    eprintln!(
        "iter {iter}: obs  col_ex={:.2} 1char={} height={} extra={} inter={} intra={:.2} hard={}",
        pdf.column_excess,
        obs.0,
        obs.1,
        obs.2,
        obs.3,
        pdf.intra_line_imbalance,
        pdf.pdf_hard_violated(pt_per_pc_col, 0.01)
    );
}

fn solve_iteration(
    base_metrics: &TableMetrics,
    response_model: &ResponseModel,
    plan: &AllocatePlan,
    current_colspec: &ColSpec,
    current_report: &TableReport,
    nogood_widths: &[Vec<f64>],
    width_cuts: &[objective::WidthCut],
    w_min: f64,
) -> Result<Vec<WidthSolution>> {
    let widths_pc = current_colspec.width_values()?;
    let lower_bounds_pc = allocate::z3_hard_lower_bounds_pc(
        &widths_pc,
        &current_report.metrics,
        current_report,
        plan.content_scale,
        &plan.content_offset_pt,
        w_min,
        plan.w_max_pc,
    );
    let problem = solve::build_problem(
        base_metrics,
        response_model,
        plan.w_max_pc,
        plan.content_scale,
        plan.content_offset_pt.clone(),
        plan.pt_per_pc_col.clone(),
        lower_bounds_pc,
        nogood_widths.to_vec(),
        width_cuts.to_vec(),
    );
    solve::solve(&problem)
}

fn log_z3_solution(iter: usize, solution: &WidthSolution, plan: &AllocatePlan) {
    let soft = objective::soft_vector(&solution.analytic);
    eprintln!(
        "iter {iter}: Z3 declared={:?} sum={:.2} analytic col_ex={:.2} soft={soft:?}",
        solution.widths_pc,
        solution.widths_pc.iter().sum::<f64>(),
        solution.analytic.column_excess,
    );
    for (j, &w) in solution.widths_pc.iter().enumerate() {
        let off = plan.content_offset_pt.get(j).copied().unwrap_or(0.0);
        let eff = allocate::content_width_pt(plan.content_scale, off, w);
        eprintln!("iter {iter} col{j}: declared={w:.2}pc effective_content={eff:.2}pt");
    }
}

fn log_iter_columns(
    iter: usize,
    metrics: &TableMetrics,
    widths_pc: &[f64],
    plan: &AllocatePlan,
    obj: &ObjectiveBreakdown,
) {
    let sum_eff: f64 = widths_pc
        .iter()
        .enumerate()
        .map(|(j, &w)| {
            let off = plan.content_offset_pt.get(j).copied().unwrap_or(0.0);
            allocate::content_width_pt(plan.content_scale, off, w)
        })
        .sum();
    eprintln!(
        "iter {iter}: effective_table_width={sum_eff:.2}pt W_max_decl={:.2}pc extra={} inter={} intra={}",
        plan.w_max_pc,
        obj.extra_lines,
        obj.inter_line_imbalance,
        obj.intra_line_imbalance,
    );
    for col in 0..metrics.columns {
        let (cl, cr) = objective::column_content_bounds(metrics, col);
        let w = widths_pc.get(col).copied().unwrap_or(0.0);
        let off = plan.content_offset_pt.get(col).copied().unwrap_or(0.0);
        let eff = allocate::content_width_pt(plan.content_scale, off, w);
        let mut max_rel = 0.0_f64;
        for cell in metrics.cells.iter().filter(|c| c.col == col) {
            for line in &cell.lines {
                max_rel = max_rel.max(crate::cell_break::line_advance_rel_pt(line, cl));
            }
        }
        let col_ex = obj.column_excess_by_col.get(col).copied().unwrap_or(0.0);
        eprintln!(
            "iter {iter} col{col}: declared={w:.2}pc eff_content={eff:.2}pt pdf_content={:.2}pt max_used={max_rel:.2} col_ex={col_ex:.2}",
            cr - cl,
        );
    }
}

fn apply_solution(base: &ColSpec, solution: &WidthSolution) -> Result<ColSpec> {
    let mut colspec = base.clone();
    colspec.set_width_values(&solution.widths_pc)?;
    Ok(colspec)
}

fn evaluate_colspec(
    preamble: &Path,
    table_body: &str,
    colspec: &str,
    pdf: &Path,
    texinputs: Option<&Path>,
    expected_columns: usize,
    weights: &crate::types::PenaltyWeights,
    quiet: bool,
    force_left: bool,
) -> Result<TableReport> {
    let compile_colspec = if force_left {
        let mut c = ColSpec::parse(colspec)?;
        c.force_left_align();
        c.format()
    } else {
        colspec.to_string()
    };
    compile_table_body_quiet(
        preamble,
        table_body,
        &compile_colspec,
        pdf,
        texinputs,
        quiet,
        force_left,
    )?;
    let metrics = observe_pdf(pdf, 0, Some(0), Some(expected_columns))?
        .into_iter()
        .next()
        .context("no table on page 0")?;
    Ok(analyze(&metrics, weights))
}

pub fn run_from_tex(
    tex: &Path,
    preamble: &Path,
    table_index: Option<usize>,
    label: Option<&str>,
    initial_colspec: Option<&str>,
    out_colspec: &Path,
    out_pdf: Option<&Path>,
    work_dir: &Path,
    texinputs: Option<&Path>,
    weights_path: Option<&Path>,
    config: &OptimizeConfig,
) -> Result<OptimizeResult> {
    let tables = read_tables_from_file(tex)?;
    let table = select_table(&tables, table_index, label)?;
    let colspec = initial_colspec.unwrap_or(&table.colspec);
    let texinputs = texinputs
        .map(PathBuf::from)
        .or_else(|| default_texinputs_for_tex(tex, preamble))
        .filter(|p| p.is_dir());

    let result = run(
        preamble,
        &table.body,
        colspec,
        out_colspec,
        out_pdf,
        work_dir,
        texinputs.as_deref(),
        weights_path,
        config,
    )?;

    if let Some(caption) = &table.caption {
        println!("{caption}");
    }
    print_summary(&result, &mut std::io::stdout())?;
    Ok(result)
}

pub fn print_summary(result: &OptimizeResult, w: &mut impl Write) -> Result<()> {
    writeln!(
        w,
        "col_excess {:.1} -> {:.1}  extra_lines {:.0} -> {:.0}",
        result.initial.column_excess,
        result.final_penalty.column_excess,
        result.initial.extra_lines,
        result.final_penalty.extra_lines,
    )?;
    writeln!(
        w,
        "colspec={}  pareto_count={}  compiles={}  improved={}  acceptable={}  infeasible={}",
        result.colspec,
        result.pareto_colspecs.len(),
        result.iterations,
        result.improved,
        result.acceptable,
        result.infeasible
    )?;
    for colspec in &result.pareto_colspecs {
        writeln!(w, "pareto_colspec={colspec}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::objective::{self, ObjectiveBreakdown};

    #[test]
    fn objective_better_prefers_lower_inter_at_same_extra_lines() {
        let a = ObjectiveBreakdown {
            extra_lines: 2.0,
            cell_slack: 100.0,
            inter_line_imbalance: 1.0,
            ..Default::default()
        };
        let b = ObjectiveBreakdown {
            extra_lines: 2.0,
            cell_slack: 100.0,
            inter_line_imbalance: 3.0,
            ..Default::default()
        };
        assert!(objective::better(&a, &b));
    }

    #[test]
    fn initial_pdf_hard_skips_iteration_need() {
        let tol = 0.01;
        let scales = vec![10.0; 2];
        let ok = ObjectiveBreakdown {
            column_excess: 1.0,
            column_excess_by_col: vec![0.5, 0.5],
            column_overflow_by_col: vec![0.0, 0.0],
            one_char_lines: 0.0,
            overflow: 0.0,
            ..Default::default()
        };
        assert!(!ok.pdf_hard_violated(&scales, tol));
        let bad = ObjectiveBreakdown {
            one_char_lines: 1.0,
            ..ok.clone()
        };
        assert!(bad.pdf_hard_violated(&scales, tol));
    }

    #[test]
    fn hard_check_rejects_column_excess() {
        let a = ObjectiveBreakdown {
            column_excess: 0.0,
            extra_lines: 2.0,
            ..Default::default()
        };
        let b = ObjectiveBreakdown {
            column_excess: 5.0,
            extra_lines: 0.0,
            ..Default::default()
        };
        assert!(!a.column_excess_discrete_violated(&[10.0], 0.01));
        assert!(b.column_excess_discrete_violated(&[10.0], 0.01));
    }

    #[test]
    fn analytic_hards_match_pdf_checks_overflow() {
        let analytic = ObjectiveBreakdown {
            overflow: 0.0,
            column_overflow_by_col: vec![0.0; 3],
            ..Default::default()
        };
        let mut pdf = analytic.clone();
        let ppc = vec![10.0; 3];
        assert!(objective::analytic_hards_match_pdf(
            &analytic, &pdf, &ppc, 0.01
        ));
        pdf.overflow = 2.0;
        assert!(!objective::analytic_hards_match_pdf(
            &analytic, &pdf, &ppc, 0.01
        ));
    }

    fn real_obj(
        one_char: f64,
        tracking: f64,
        height: f64,
        extra: f64,
        inter: f64,
        overflow: f64,
    ) -> ObjectiveBreakdown {
        ObjectiveBreakdown {
            one_char_lines: one_char,
            tracking_pt: tracking,
            table_height_lines: height,
            extra_lines: extra,
            inter_line_imbalance: inter,
            overflow,
            page: overflow,
            ..Default::default()
        }
    }

    #[test]
    fn choose_real_best_rejects_worse_tracking() {
        let tol = 0.01;
        let baseline = real_obj(0.0, 2.0, 5.0, 1.0, 0.0, 0.0);
        let worse = real_obj(0.0, 5.0, 5.0, 1.0, 0.0, 0.0);
        let keys = vec!["b".into()];
        assert_eq!(
            super::choose_real_best(&baseline, &[worse], tol, &keys),
            None
        );
    }

    #[test]
    fn choose_real_best_keeps_ties_on_baseline() {
        let tol = 0.01;
        let baseline = real_obj(1.0, 2.0, 5.0, 1.0, 0.0, 0.0);
        let tie = real_obj(1.0, 2.0, 5.0, 1.0, 0.0, 0.0);
        let keys = vec!["c".into()];
        assert_eq!(super::choose_real_best(&baseline, &[tie], tol, &keys), None);
    }

    #[test]
    fn choose_real_best_picks_strictly_better() {
        let tol = 0.01;
        let baseline = real_obj(2.0, 3.0, 6.0, 2.0, 1.0, 0.0);
        let better = real_obj(1.0, 3.0, 6.0, 2.0, 1.0, 0.0);
        let keys = vec!["a".into()];
        assert_eq!(
            super::choose_real_best(&baseline, &[better], tol, &keys),
            Some(0)
        );
    }

    #[test]
    fn choose_real_best_prefers_hard_ok_when_baseline_overflows() {
        let tol = 0.01;
        let baseline = real_obj(0.0, 0.0, 5.0, 0.0, 0.0, 2.0);
        let fixed = real_obj(1.0, 1.0, 6.0, 1.0, 1.0, 0.0);
        let keys = vec!["x".into()];
        assert_eq!(
            super::choose_real_best(&baseline, &[fixed], tol, &keys),
            Some(0)
        );
    }

    #[test]
    fn pareto_dominates_real_requires_strict_improvement_on_one_axis() {
        let tol = 0.01;
        let a = real_obj(1.0, 2.0, 5.0, 1.0, 0.0, 0.0);
        let b = real_obj(1.0, 2.0, 5.0, 1.0, 0.0, 0.0);
        assert!(!super::pareto_dominates_real(&a, &b, tol));
        let better = real_obj(0.0, 2.0, 5.0, 1.0, 0.0, 0.0);
        assert!(super::pareto_dominates_real(&better, &a, tol));
        let tradeoff = real_obj(0.0, 1.0, 6.0, 1.0, 0.0, 0.0);
        assert!(!super::pareto_dominates_real(&tradeoff, &a, tol));
        assert!(!super::pareto_dominates_real(&a, &tradeoff, tol));
    }

    #[test]
    fn choose_real_best_rejects_tracking_gain_with_height_loss() {
        let tol = 0.01;
        let baseline = real_obj(0.0, 10.0, 11.0, 0.0, 0.0, 0.0);
        let worse_height = real_obj(0.0, 9.0, 23.0, 0.0, 0.0, 0.0);
        let keys = vec!["narrow".into()];
        assert_eq!(
            super::choose_real_best(&baseline, &[worse_height], tol, &keys),
            None
        );
    }

    #[test]
    fn choose_real_best_picks_pareto_superior_candidate() {
        let tol = 0.01;
        let baseline = real_obj(2.0, 3.0, 6.0, 2.0, 1.0, 0.0);
        let better = real_obj(1.0, 2.0, 5.0, 1.0, 0.0, 0.0);
        let keys = vec!["all-better".into()];
        assert_eq!(
            super::choose_real_best(&baseline, &[better], tol, &keys),
            Some(0)
        );
    }

    #[test]
    fn choose_real_best_keeps_hard_adoption_when_baseline_infeasible() {
        let tol = 0.01;
        let baseline = real_obj(5.0, 5.0, 10.0, 5.0, 5.0, 1.0);
        let feasible = real_obj(5.0, 5.0, 12.0, 5.0, 5.0, 0.0);
        let keys = vec!["feas".into()];
        assert_eq!(
            super::choose_real_best(&baseline, &[feasible], tol, &keys),
            Some(0)
        );
    }

    #[test]
    fn choose_real_best_prefers_lower_column_excess_on_soft_tie() {
        let tol = 0.01;
        let baseline = real_obj(1.0, 0.0, 5.0, 0.0, 0.0, 0.0);
        let mut wide = real_obj(0.0, 0.0, 5.0, 0.0, 0.0, 0.0);
        wide.column_excess = 50.0;
        let mut narrow = real_obj(0.0, 0.0, 5.0, 0.0, 0.0, 0.0);
        narrow.column_excess = 5.0;
        let keys = vec!["wide".into(), "narrow".into()];
        assert_eq!(
            super::choose_real_best(&baseline, &[wide, narrow], tol, &keys),
            Some(1)
        );
    }


    #[test]
    fn choose_real_best_skips_dominated_among_beating_candidates() {
        let tol = 0.01;
        let baseline = real_obj(2.0, 3.0, 6.0, 2.0, 1.0, 0.0);
        let dominated = real_obj(1.0, 3.0, 6.0, 2.0, 1.0, 0.0);
        let dominator = real_obj(1.0, 2.0, 5.0, 2.0, 1.0, 0.0);
        let keys = vec!["dom".into(), "win".into()];
        assert_eq!(
            super::choose_real_best(&baseline, &[dominated, dominator], tol, &keys),
            Some(1)
        );
    }

    #[test]
    fn resolve_output_colspec_keeps_raw_when_baseline_wins() {
        let raw = "@{}cl@{}".to_string();
        let normalized = "|p{13.50pc}|p{13.50pc}|".to_string();
        let candidates = vec!["|p{1pc}|".to_string()];
        assert_eq!(
            super::resolve_output_colspec(
                None,
                &candidates,
                &raw,
                &normalized,
                super::RealBaselineKind::Raw,
            ),
            raw,
        );
    }

    #[test]
    fn resolve_output_colspec_uses_normalized_when_fallback_baseline_wins() {
        let raw = "@{}cl@{}".to_string();
        let normalized = "|p{13.50pc}|p{13.50pc}|".to_string();
        let candidates = vec!["|p{1pc}|".to_string()];
        assert_eq!(
            super::resolve_output_colspec(
                None,
                &candidates,
                &raw,
                &normalized,
                super::RealBaselineKind::Normalized,
            ),
            normalized,
        );
    }

    #[test]
    fn resolve_output_colspec_picks_candidate_when_chosen() {
        let raw = "@{}cl@{}".to_string();
        let normalized = "|p{13.50pc}|".to_string();
        let candidates = vec!["|p{2pc}|".to_string(), "|p{3pc}|".to_string()];
        assert_eq!(
            super::resolve_output_colspec(
                Some(1),
                &candidates,
                &raw,
                &normalized,
                super::RealBaselineKind::Raw,
            ),
            "|p{3pc}|",
        );
    }
}
