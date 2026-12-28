# Documents

Convert documents, read text from pictures and work with PDFs. [Run any program](programs.md) has the setup: the filesystem, and the
`run()` function the page examples use.

```dockerfile
FROM alpine:3.22
RUN apk add --no-cache pandoc-cli tesseract-ocr tesseract-ocr-data-eng ghostscript
```

## Convert with pandoc

pandoc reads and writes Markdown, HTML, Word, LaTeX, EPUB and many more. In a page, Markdown in and a Word file out:

```js
const docx = await run(["pandoc", "-f", "markdown", "-t", "docx", "-o", "-"], "# Report\n\nHello.");
link.href = URL.createObjectURL(docx);
link.download = "report.docx";
```

A Word file the visitor picked, as HTML:

```js
const html = await run(
  ["pandoc", "-f", "docx", "-t", "html"],
  new Uint8Array(await file.arrayBuffer()),
);
```

That HTML comes from someone's document. Clean it before you put it in your page, or show it in a sandboxed `<iframe>`.

Natively, with `report.md` in the filesystem:

```sh
armless-exec --fs site --cwd /root --plain-std pandoc report.md -t html > report.html
```

A short page takes about half a second.

## Read text from a picture

Tesseract does the reading. In a page:

```js
const text = await run(
  ["tesseract", "-", "-", "-l", "eng"],
  new Uint8Array(await file.arrayBuffer()),
);
console.log(await text.text());
```

Natively:

```sh
armless-exec --fs site --cwd /root --plain-std tesseract scan.png - -l eng
```

For another language, add its package, such as `tesseract-ocr-data-por`, and name it after `-l`. Recognition is slow on an emulated CPU: one
line of text took 9 seconds natively. Cut the picture down to the text first.

## PDFs with Ghostscript

| to | command |
|---|---|
| draw the pages as pictures | `gs -q -dNOPAUSE -dBATCH -sDEVICE=png16m -r100 -sOutputFile=page%d.png in.pdf` |
| take the text out | `gs -q -dNOPAUSE -dBATCH -sDEVICE=txtwrite -sOutputFile=- in.pdf` |
| make it smaller | `gs -q -dNOPAUSE -dBATCH -sDEVICE=pdfwrite -dPDFSETTINGS=/ebook -sOutputFile=out.pdf in.pdf` |
| keep pages 2 to 4 | `gs -q -dNOPAUSE -dBATCH -sDEVICE=pdfwrite -dFirstPage=2 -dLastPage=4 -sOutputFile=out.pdf in.pdf` |

In a page, the text of a PDF the visitor picked:

```js
await run(["sh", "-c", "cat > in.pdf"], new Uint8Array(await file.arrayBuffer()));
const text = await run([
  "gs", "-q", "-dNOPAUSE", "-dBATCH", "-sDEVICE=txtwrite", "-sOutputFile=-", "in.pdf",
]);
```

A scanned PDF has pictures and no text. Draw its pages with the first command, and give them to Tesseract.
