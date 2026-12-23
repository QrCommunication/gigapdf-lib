# Font fixtures

The SC, TC and KR fixtures are regular-weight subsets of the official variable
fonts from the `google/fonts` repository, downloaded on 2026-12-24. Each is
licensed under the SIL Open Font License 1.1; the corresponding
`NotoSans*-OFL.txt` notice comes from the same upstream directory.

| Fixture | Upstream source | Original SHA-256 | Subset SHA-256 |
|---|---|---|---|
| `notosanssc-subset.ttf` | `https://raw.githubusercontent.com/google/fonts/main/ofl/notosanssc/NotoSansSC%5Bwght%5D.ttf` | `a3041811a78c361b1de50f953c805e0244951c21c5bd412f7232ef0d899af0da` | `af0c1b5110b6e94c4e625d2295e716df925fcc0ff142df16bb6767651ed66955` |
| `notosanstc-subset.ttf` | `https://raw.githubusercontent.com/google/fonts/main/ofl/notosanstc/NotoSansTC%5Bwght%5D.ttf` | `864727d210d54f2537bbe23b3a839436c3992af72de9322af5270897246bd44f` | `40bb12984570e6e9ac110711c0898f290c91a14fc18e52a26247808961cb685f` |
| `notosanskr-subset.ttf` | `https://raw.githubusercontent.com/google/fonts/main/ofl/notosanskr/NotoSansKR%5Bwght%5D.ttf` | `194018e6b2b293a7964f037b25c0249ce1418bc9ab3c971060a03aa57861e252` | `8c4b523281ab3983de83f0c9690742dd13c8bde6411fe73fbc9b87cd1724f870` |

The subsets were produced with fontTools by instantiating `wght=400` with
`updateFontNames=True`, then applying `fontTools.subset` to the corpus below.
All layout features, name IDs and name languages were retained, along with the
notdef glyph and outline and the recommended glyphs.

- SC (`zh-CN`): `简体中文 测试 文档`
- TC (`zh-Hant`): `繁體中文 測試 文件`
- KR (`ko`): `한국어 테스트 문서`
