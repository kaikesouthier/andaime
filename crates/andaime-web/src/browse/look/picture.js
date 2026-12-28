// Makes the picture a model gets out of a capture of the page: a tall page is laid out in columns
// read from left to right (one narrow strip would be unreadable once it is made small enough), cut
// between lines rather than through them, and the whole is a JPEG small enough to send.
async (page, capture, { width, side, bytes }) => {
  const GAP = 24;
  const raw = Uint8Array.from(atob(capture), (c) => c.charCodeAt(0));
  const image = await createImageBitmap(new Blob([raw]));
  const dots = image.width / width;
  const height = image.height / dots;

  // As few columns as show the page about as large as more of them would.
  const fit = (n) => Math.min(dots, side / (n * width + (n - 1) * GAP), side / (height / n));
  let columns = 1;
  for (let n = 2; n <= 6; n++) if (fit(n) > fit(columns) * 1.15) columns = n;

  const pen = (w, h) => new OffscreenCanvas(Math.max(1, Math.round(w)), Math.max(1, Math.round(h))).getContext("2d");
  // The row near `ideal` with the least drawn across it: a gap between lines, if there is one.
  const quiet = (ideal) => {
    const reach = Math.round(Math.min(120, height / columns / 6) * dots);
    const top = Math.max(1, Math.round(ideal * dots) - reach);
    const rows = Math.min(image.height - top - 1, reach * 2);
    const w = Math.min(400, image.width);
    const strip = pen(w, rows);
    strip.drawImage(image, 0, top, image.width, rows, 0, 0, w, rows);
    const { data } = strip.getImageData(0, 0, w, rows);
    let best = { row: Math.round(rows / 2), noise: Infinity };
    for (let y = 1; y < rows - 1; y++) {
      let noise = 0;
      for (let i = (y * w + 1) * 4; i < (y + 1) * w * 4; i += 4) {
        noise += Math.abs(data[i] - data[i - 4]) + Math.abs(data[i + 1] - data[i - 3]) + Math.abs(data[i + 2] - data[i - 2]);
      }
      noise += Math.abs(y - rows / 2) * 0.5;
      if (noise < best.noise) best = { row: y, noise };
    }
    return (top + best.row) / dots;
  };
  const cuts = [0];
  for (let n = 1; n < columns; n++) cuts.push(quiet((height / columns) * n));
  cuts.push(height);
  const tallest = Math.max(...cuts.slice(1).map((c, n) => c - cuts[n]));

  let scale = Math.min(dots, side / (columns * width + (columns - 1) * GAP), side / tallest);
  let quality = 0.8;
  let blob;
  for (;;) {
    const paper = pen((columns * width + (columns - 1) * GAP) * scale, tallest * scale);
    paper.fillStyle = "#808080";
    paper.fillRect(0, 0, paper.canvas.width, paper.canvas.height);
    paper.imageSmoothingQuality = "high";
    for (let n = 0; n < columns; n++) {
      const part = cuts[n + 1] - cuts[n];
      paper.drawImage(image, 0, cuts[n] * dots, image.width, part * dots, n * (width + GAP) * scale, 0, width * scale, part * scale);
    }
    for (; ; quality -= 0.1) {
      blob = await paper.canvas.convertToBlob({ type: "image/jpeg", quality });
      if (blob.size <= bytes || quality < 0.45) break;
    }
    if (blob.size <= bytes || scale < 0.2) {
      const data = new Uint8Array(await blob.arrayBuffer());
      let text = "";
      for (let i = 0; i < data.length; i += 32768) text += String.fromCharCode(...data.subarray(i, i + 32768));
      return { data: btoa(text), width: paper.canvas.width, height: paper.canvas.height, columns };
    }
    // Still too heavy: a little smaller, at a quality that keeps letters clean.
    scale *= 0.85;
    quality = 0.6;
  }
}
