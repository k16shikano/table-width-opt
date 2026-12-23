# table-width-opt 仕様

## 1. 目的

任意のTeX表断片に対し、列幅（colspec内の`p`列や`m`列のpc値）を調整して、組版済みPDFが視覚的に妥当になるcolspecを返すコマンドラインツールである。

評価根拠はPDFの計測のみとする。
列幅の探索にはZ3を使い、候補の検証には実際の組版とPDF計測を使う。

## 2. スコープ

- 決定変数：colspec内の各列の宣言幅（pc、0.05pc刻み）。
- 列の揃え：`l`、`c`、`r`の列は、それぞれ`\raggedright`、`\centering`、`\raggedleft`を付けた`p`列へ正規化する。幅のない列には、27pcから幅のある列の合計を引いた残りを等分して与える。
- 縦罫の有無は問わない。列の境界は縦罫から取るのが基本であり、縦罫から取れないときは各行の文字の左端のクラスタから推定する。
- 計測の対象は、表の断片を単独で組んだPDFの1ページ目にある先頭の表である。ページをまたぐ表やセル結合は対象外とする。
- 現状の実装は、組版に`uplatex`と`dvipdfmx`、PDFの読み取りに`pdfium-render`（`libpdfium.so`）を使う。

## 3. アーキテクチャ

```
compile → observe → score   （PDFからmetricsと評価値を算出）
        ↕
   optimize: 初回計測 → [Z3 solve → 測定用compile/observe → モデルや制約の更新]（反復） → 本番組版での最終選択
```

- **pdf / observe**：PDFから文字（`tight_bounds`優先）と罫線（パスオブジェクト）を取り出し、表、行、列、セル、セル内の行を復元する。送り幅の補正（`calibrate_glyph_advances`）と列内側の余白推定（`compute_content_insets`）もここで行う。
- **cell_break / response_model**：計測PDFの文字の並びから、セルごとに「宣言幅`w`に対する折返し結果」を返す階段状の応答モデルを作る。反復で得た実測の折返しを区分として足し、単調性（`enforce_line_monotonicity`）を保つ。
- **allocate**：計測結果から、宣言幅と内容幅の一次近似（`scale`と`offset_j`）、宣言幅合計の上限`W_max`、列ごとの下限`L_j`（`z3_hard_lower_bounds_pc`）を算出する。
- **solve**：列幅`w_j`（0.05pc単位の整数）をZ3の変数とし、応答モデルを`if-then-else`の連鎖で符号化して、辞書式最小化とパレート列挙を行う。
- **optimize**：初回計測、Z3と測定用PDFによる照合の反復、本番の組み方での最終選択を実行する。

## 4. 測定用の組み方と本番の組み方

反復中の計測に使うPDF（**測定用**）では、`compile.rs`が次の三つを加える。

- `\caption`と直後の`\label`を取り除く。
- `\centering`と`\raggedleft`を`\raggedright`に置き換える。
- `measure-rules.tex`を`\input`し、`\arrayrulewidth`を1.6ptに太くしたうえで、文書先頭に幅`\linewidth`、高さ0.4ptの版面幅マーカーを置く。

最終段の比較（**本番の組み方**）では、これらの細工を使わず、元の揃えとキャプションをそのまま残して組む。

## 5. 数学モデル（Z3）

### 5.1 決定変数と定数

- `w_j`：列`j`の宣言幅（0.05pc単位の整数）。
- `W_max`：版面幅から列ごとの固定の幅の総和を引き、`scale`で割って単位に丸めた上限。
- `L_j`：列`j`の下限。最小内容幅（分割できない区間の最大幅 + 2.0pt）、不要な折返しを避ける下限、前回の計測でのはみ出し実績の最大値から求める。総和が`W_max`を超えるときは不要な折返し下限を外し、それでも超えるときは右余白の大きい列から`w_min`まで削る。
- `content_j(w)`：列`j`の内容幅`scale × 0.05 × w + offset_j`（ミリpt）。
- `maxline_j(w)`：列`j`の全セルについて、幅`w`のときの最長行幅の最大値（ミリpt）。
- `allow_j`：列の余りの許容`FIT_MARGIN_PT + 0.05 × ppc_j`（ミリpt、`FIT_MARGIN_PT = 2.0pt`）。

### 5.2 応答モデル（区分関数）

各セルについて、折返し結果が変わるしきい値ごとに貪欲な折返しを実行し、`LayoutCandidate`（行数、行ごとの文字数、行ごとの幅、一文字行の数、`split_expr_breaks`）を並べた表を作る。
Z3では、この表を`w_j ≥ threshold`による`if-then-else`の連鎖に符号化する。
セルごとにlayoutを選ぶ独立のBool変数は置かない。

### 5.3 硬制約

`solve_with_fit`は次をすべて課す。

| 名前 | 式 | 意味 |
|---|---|---|
| `lower_bound` | `w_j ≥ L_j` | 列の下限 |
| `candidate_widths` | `w_j ∈ S_j` | 最長行の幅が変わる境目付近の候補集合（`column_width_candidates`） |
| `nogood` | `∨_j (w_j ≠ u_j)` | 試して外れた幅の組の再出力禁止 |
| `cut_at_most`、`cut_at_least` | `w_j ≤ m`、`w_j ≥ m` | 実測の違反から導いた列ごとの上限と下限 |
| `fit_gap` | `−allow_j ≤ content_j(w_j) − maxline_j(w_j) ≤ allow_j` | 列の余りの許容 |
| `sum_width` | `Σ w_j ≤ W_max` | 版面幅への収まり |
| `no_one_char_line` | 各セルの一文字行数`= 0` | 一文字行の禁止 |
| `line_count_guard` | `lines_i ≤ max_{k≠i} lines_k + 2` | セル間の行数差の上限 |

解なしになったとき、`solve`は次の三段で制約を緩める。

1. 全制約を課す。
2. `fit_gap`を外す。
3. `cut_at_most`と`cut_at_least`も外す。

### 5.4 目的関数と解の列挙

次の三つを、この順に二分探索で辞書式最小化する。

1. `split_expr`：全セルの`split_expr_breaks`（括弧が開いたままの改行回数）の総和。
2. `column_error`：列ごとの`max(0, |content_j − 2000 − maxline_j| − unit_milli)`の総和（最長行が内容幅より2pt短い状態を目標とする）。
3. `extra_lines`：全セルの`n_lines − 1`の総和。

三つの最小値を固定したあと、ブロッキング節で最大256組まで列挙し、`inter_line_imbalance`（同列セルの行数の最大と最小の差の総和）と`intra_line_imbalance`（複数行セル内の行幅の最大と最小の差の総和）の二軸でパレート選別する。

## 6. 反復と最終選択（optimize）

### 6.1 測定用PDFでの照合反復

上限は`--max-iter`（既定24）、1反復あたり組版する候補は最大16組である。
ここでの硬制約は`pdf_hard_violated`であり、はみ出し（0.5pt超）、一文字行、列の余りの許容超過のいずれかで真になる。

1. 入力のcolspecを`p`列へ正規化して測定用に組み、表構造と初期の応答モデルを作る。
2. `WidthProblem`をZ3で解く。
3. 返った候補を順に測定用に組んで計測する。
4. `pdf_hard_violated`が偽であれば、検証済みの候補（`verified`）へ加える。さらに予測した`extra_lines`、`inter_line_imbalance`、`intra_line_imbalance`、セル間の余白ばらつきが実測と一致すれば、反復を終える。
5. 硬制約は満たすが予測と一致しないときは、実測した折返しを応答モデルへ足して次の候補へ進む。
6. 硬制約を破るときは、実測した折返しを応答モデルへ足したうえで、`monotonic_width_cuts_from_pdf`が導く`cut`（導けなければ`nogood`）を足し、次の反復へ進む。

### 6.2 本番の組み方での選択

反復で得た`verified`（空のときは最良の評価済み候補、および条件を満たせば`unnecessary_wrap_width_candidate`）を、測定用の細工なしで組み直し、同じ組み方で組んだ入力のcolspecと比べる。

- 硬制約（`real_hard_ok`）：はみ出しと版面外のみ。一文字行と列の余りは入らない。
- ソフト指標：次の六つでパレート支配関係を取り、非支配候補の中から末尾に`column_excess`を加えた七つの辞書式最小を選ぶ。
  1. `one_char_lines`
  2. `tracking_pt`
  3. `split_expr_breaks`
  4. `table_height_lines`
  5. `extra_lines`
  6. `inter_line_imbalance`
- 入力のcolspecより優る候補がなければ、入力のcolspecをそのまま出力する。
- `acceptable`は最終出力が`real_hard_ok`を満たすこと、`infeasible`は反復の代表候補が測定用の`pdf_hard_violated`を満たさないことを表す。

## 7. 禁止事項

- セルごとのlayoutを選ぶ独立のBool変数
- 個別表向けの分岐、定数、手書きcolspec
- 総当たりでの大量コンパイル
