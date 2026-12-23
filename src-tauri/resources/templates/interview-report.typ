#let d = json("report-data.json")
#let accent = rgb("#12685e")
#set page(paper: "a4", margin: (top: 23mm, bottom: 21mm, x: 20mm),
  header: context [#text(size: 8pt, fill: accent, weight: "bold")[CAREEROS / INTERVIEW] #h(1fr) #text(size: 7.5pt, fill: gray)[#d.date.slice(0, 10)]],
  footer: context [#line(length: 100%, stroke: 0.4pt + rgb("#dbe2df")) #v(3pt) #text(size: 7.5pt, fill: gray)[Private interview record] #h(1fr) #text(size: 7.5pt, fill: gray)[#counter(page).display("1 / 1", both: true)]])
#set text(font: ("PingFang SC", "Noto Sans CJK SC", "Microsoft YaHei", "Arial"), size: 10pt, fill: rgb("#243d36"), lang: "en")
#set par(leading: 0.68em, spacing: 0.9em)
#show heading.where(level: 1): it => block(above: 19pt, below: 9pt, breakable: false)[#text(size: 16pt, weight: "bold", fill: accent)[#it.body]]
#show heading.where(level: 2): it => block(above: 12pt, below: 6pt, breakable: false)[#text(size: 11pt, weight: "bold")[#it.body]]
#text(size: 9pt, weight: "bold", fill: accent)[INTERVIEW REVIEW / 面试复盘]
#v(8pt)
#text(size: 24pt, weight: "bold")[#d.title]
#v(8pt)
#text(size: 10pt, fill: gray)[#d.role #if d.company != "" [ · #d.company]]
#v(15pt)
#block(width: 100%, inset: 11pt, fill: rgb("#eef5f2"), radius: 4pt)[
  #grid(columns: (1fr, 1fr, 1fr), gutter: 10pt,
    [#text(size: 8pt, fill: gray)[模式 / MODE] #linebreak() #text(weight: "bold")[#upper(d.mode)]],
    [#text(size: 8pt, fill: gray)[实际发言 / SPEECH] #linebreak() #text(weight: "bold")[#d.candidateMessages / #d.messages]],
    [#text(size: 8pt, fill: gray)[参考答案 / SUGGESTIONS] #linebreak() #text(weight: "bold")[#d.answers]])
]
#v(6pt)
#text(size: 7.5pt, fill: gray)[Model: #d.model · Language: #d.language]
#v(12pt)
#for b in d.blocks {
  if b.kind == "section" { heading(level: 1, b.text) }
  else if b.kind == "heading" { heading(level: 2, b.text) }
  else if b.kind == "speaker" { block(above: 10pt, below: 2pt)[#text(size: 8pt, weight: "bold", fill: accent)[#b.text]] }
  else if b.kind == "code" {
    block(width: 100%, inset: 10pt, fill: rgb("#f4f6f5"), radius: 3pt, breakable: true)[
      #set text(font: ("Menlo", "Consolas", "Noto Sans Mono", "PingFang SC"), size: 8pt, ligatures: false)
      #for line in b.text.split("\n") { box(width: 100%)[#text(line)] }
    ]
  }
  else if b.kind == "quote" { block(width: 100%, inset: (left: 10pt, y: 5pt), stroke: (left: 1.5pt + rgb("#a4c8be")), breakable: true)[#text(size: 8.5pt, fill: rgb("#64786f"))[#b.text]] }
  else if b.kind == "bullet" { list(b.text) }
  else { par(b.text) }
}
