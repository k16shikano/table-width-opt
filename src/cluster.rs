pub fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut v: Vec<f64> = values.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = v.len() / 2;
    if v.len() % 2 == 0 {
        (v[mid - 1] + v[mid]) / 2.0
    } else {
        v[mid]
    }
}

pub fn cluster_1d(values: &[f64], threshold: f64) -> Vec<f64> {
    cluster_1d_groups(values, threshold)
        .into_iter()
        .map(|g| {
            let ys: Vec<f64> = g.iter().map(|&i| values[i]).collect();
            median(&ys)
        })
        .collect()
}

/// 一次元クラスタ。各点を代表 y への距離が `threshold` 以内の群に割り当てる（連鎖型ではない）。
/// 返り値は元配列のインデックス群（値の昇順ではなく割当順）。
pub fn cluster_1d_groups(values: &[f64], threshold: f64) -> Vec<Vec<usize>> {
    if values.is_empty() {
        return Vec::new();
    }
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|&a, &b| {
        values[a]
            .partial_cmp(&values[b])
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut centers: Vec<f64> = Vec::new();

    for &i in &order {
        let y = values[i];
        let mut best_group: Option<usize> = None;
        let mut best_dist = f64::INFINITY;
        for (gi, &center) in centers.iter().enumerate() {
            let d = (y - center).abs();
            if d <= threshold && d < best_dist {
                best_dist = d;
                best_group = Some(gi);
            }
        }
        if let Some(gi) = best_group {
            groups[gi].push(i);
            let ys: Vec<f64> = groups[gi].iter().map(|&j| values[j]).collect();
            centers[gi] = median(&ys);
        } else {
            groups.push(vec![i]);
            centers.push(y);
        }
    }
    groups
}

pub fn y_center(y0: f64, y1: f64) -> f64 {
    (y0 + y1) / 2.0
}

pub fn x_center(x0: f64, x1: f64) -> f64 {
    (x0 + x1) / 2.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_1d_groups_center_based_avoids_chain_merge() {
        let ys = [0.0, 7.0, 14.0, 21.0];
        let threshold = 8.0;
        let groups = cluster_1d_groups(&ys, threshold);
        assert_eq!(groups.len(), 2, "chain merge would yield 1 group");
        let mut sets: Vec<Vec<usize>> = groups
            .into_iter()
            .map(|mut g| {
                g.sort();
                g
            })
            .collect();
        sets.sort();
        assert_eq!(sets, vec![vec![0, 1], vec![2, 3]]);
    }
}