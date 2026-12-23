# table-width-opt

LaTeXの表環境の最適な列幅を探索するやつ。

- `tabular`、`tabulary`、`longtable`に対応
- 現状の実装は、組版に`uplatex`と`dvipdfmx`を呼ぶ
- 出力の列指定子はすべて`p{...}`（または`m{...}`）になる。入力の`l`、`c`、`r`は、それぞれ`>{\raggedright\arraybackslash}p{...}`、`>{\centering\arraybackslash}p{...}`、`>{\raggedleft\arraybackslash}p{...}`へ変換される

![three-col fixtureの探索過程](search.gif)

詳しい仕様は`docs/SPEC.md`にある。

## ざっくりとした使い方

```bash
$ ./target/release/table-width-opt optimize \
  --tex table-source.tex \                    # 表が含まれているTeXソース
  --preamble examples/minimal-preamble.tex \  # \documentclassから\begin{document}までに使いたいやつ
  --work-dir /tmp \                           # uplatexの作業ディレクトリ
  --out-colspec out.colspec \                 # 割り出した列指定子
```

## 表の指定方法

デフォルトでは`table-source.tex`の先頭の表だけを処理する。
それ以外の表を処理するには`--table-index`か`--label`を指定する。
指定すべき値は`extract`というサブコマンドで`--list`オプションを指定するとわかる。

```bash
$ ./target/release/table-width-opt extract --tex ../../book/book.tex --list
[0] （表1のキャプション）  5列  colspec=|p{7.0pc}|m{2.00pc}|m{2.00pc}|m{2.00pc}|m{2.00pc}|
     label=table1
[1] ...
```

## 人間による試行に便利なオプション

入力に`l`、`c`、`r`など幅のない列が含まれるときは、27pcから幅のある列の合計を引いた残りを等分した`p{}`列にして初回計測を行う。
初期の列幅を明示して試したいときは、`--colspec '...'`を使う。

探索の反復上限（既定は24）を変えるには、`--max-iter`を指定する。
最終的な組版結果をPDFで見たいときは、`--out-pdf out.pdf`を指定する。

試行錯誤にあたって途中経過を観察するには、このへんのサブコマンドを使うとよい。

- observe --pdf out.pdf --out metrics.json
- report --pdf out.pdf

## ビルド

Rustで実装されているので、cargoを使う。

```bash
$ cargo build --release
```

このへんに依存している。

- Rust 2021
- [Z3](https://github.com/Z3Prover/z3)（`libz3`。ビルド時に`cmake`が必要になることがあります）
- PDF計測：[pdfium-render](https://crates.io/crates/pdfium-render)（実行時のカレントディレクトリに`libpdfium.so`が必要）

テストではPDF計測のための回帰用フィクスチャ`tests/fixtures/`を使う。

```bash
$ cargo test --lib
```
