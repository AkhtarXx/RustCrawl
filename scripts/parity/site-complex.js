// Complex test fixtures: serves hard pages for accuracy + speed testing.
// Serves on the port from env PORT (default 8099).
// This creates pages that stress: deep nesting, tables, multi-language,
// PDFs, meta tags, JS rendering, crawl graphs, and edge cases.

const http = require('http');
const fs = require('fs');
const path = require('path');

const PORT = parseInt(process.env.PORT || '8099');
const DIR = path.join(__dirname, 'fixtures-complex');

// Generate a deep nested page with N elements
function deepPage(n) {
  let html = '<!doctype html><html><head><title>Deep Test</title></head><body><main>';
  let depth = '';
  for (let i = 0; i < n; i++) {
    depth += `<div class="level-${i}"><h${Math.min(i+1,6)}>Level ${i}</h${Math.min(i+1,6)}><p>Content at depth ${i} with enough text to be meaningful. Item ${i} of ${n} in the nested structure test.</p>`;
  }
  html += depth;
  for (let i = 0; i < n; i++) html += '</div>';
  html += '</main></body></html>';
  return html;
}

// Complex tables with rowspan/colspan
function tablesPage() {
  return `<!doctype html><html><head><title>Complex Tables</title></head><body><main>
<h1>Table Test Page</h1>
<h2>Simple Table</h2>
<table>
<thead><tr><th>Name</th><th>Price</th><th>Qty</th></tr></thead>
<tbody>
<tr><td>Widget</td><td>$9.99</td><td>100</td></tr>
<tr><td>Gadget</td><td>$19.99</td><td>50</td></tr>
<tr><td>Doohickey</td><td>$4.99</td><td>200</td></tr>
</tbody></table>
<h2>Rowspan/Colspan Table</h2>
<table border="1">
<tr><th rowspan="2">Category</th><th colspan="2">Q1</th><th colspan="2">Q2</th></tr>
<tr><th>Sales</th><th>Profit</th><th>Sales</th><th>Profit</th></tr>
<tr><td>Electronics</td><td>100</td><td>20</td><td>150</td><td>35</td></tr>
<tr><td>Clothing</td><td>80</td><td>15</td><td>90</td><td>18</td></tr>
</table>
<h2>Nested Table</h2>
<table><tr><td>
  <table><tr><td>Inner cell A</td><td>Inner cell B</td></tr></table>
</td><td>Outer cell</td></tr></table>
</main></body></html>`;
}

// Multi-language content
function multilangPage() {
  return `<!doctype html><html><head><title>Multi-language Test</title></head><body><main>
<h1>Multilingual Content Test</h1>
<h2>English</h2><p>This is English text for testing language handling and character encoding.</p>
<h2>العربية</h2><p>هذا نص عربي لاختبار معالجة اللغة. الترميز والاتجاه من اليمين إلى اليسار.</p>
<h2>中文</h2><p>这是用于测试语言处理的中文文本。编码和字符集很重要。</p>
<h2>Русский</h2><p>Это русский текст для проверки обработки языка. Кодировка и направление письма.</p>
<h2>日本語</h2><p>これは言語処理をテストするための日本語テキストです。文字エンコーディング。</p>
<h2>हिन्दी</h2><p>यह भाषा प्रसंस्करण के परीक्षण के लिए हिन्दी पाठ है। एन्कोडिंग और दिशा।</p>
<h2>Emoji & Special</h2><p>🎉🚀💯 © ® ™ — – … € £ ¥ § ¶ † ‡ • </p>
</main></body></html>`;
}

// JS-heavy page (needs browser to render)
function jsHeavyPage() {
  return `<!doctype html><html><head><title>JS Heavy Page</title></head><body>
<div id="root"></div>
<script>
  // Simulate a heavy JS app
  const items = [];
  for (let i = 0; i < 100; i++) {
    items.push({ id: i, name: 'Item ' + i, desc: 'Description for item ' + i + ' with more text to make it realistic.' });
  }
  const html = '<main><h1>JS Rendered App</h1>' +
    '<div id="item-list">' + items.map(x =>
      '<div class="item" data-id="' + x.id + '"><h3>' + x.name + '</h3><p>' + x.desc + '</p></div>'
    ).join('') + '</div></main>';
  setTimeout(() => { document.getElementById('root').innerHTML = html; }, 50);
</script>
</body></html>`;
}

// Meta tag heavy page
function metaPage() {
  return `<!doctype html><html><head>
<title>Meta Tag Test</title>
<meta name="description" content="A page rich in meta tags for testing metadata extraction.">
<meta name="keywords" content="test,meta,tags,extraction,rust,typescript">
<meta name="robots" content="index, follow">
<meta name="author" content="Test Author">
<meta property="og:title" content="OG Meta Tag Test">
<meta property="og:description" content="OpenGraph description for the test page.">
<meta property="og:image" content="/og-image.png">
<meta property="og:url" content="http://example.com/meta">
<meta property="og:type" content="article">
<meta property="article:published_time" content="2026-12-17T00:00:00Z">
<meta property="article:modified_time" content="2026-12-17T06:00:00Z">
<meta property="article:tag" content="testing">
<meta property="article:section" content="Technology">
<meta name="twitter:card" content="summary_large_image">
<meta name="twitter:title" content="Twitter Meta Test">
<meta name="twitter:description" content="Twitter card description for testing.">
<meta name="twitter:image" content="/twitter-image.png">
<meta name="dc.title" content="Dublin Core Title">
<meta name="dc.description" content="Dublin Core description for testing.">
<link rel="canonical" href="http://example.com/canonical">
<link rel="icon" href="/favicon.ico">
</head><body><main><h1>Meta Tag Test</h1><p>This page has extensive meta tags for testing metadata extraction accuracy.</p></main></body></html>`;
}

// Generate crawl site with N pages linked in a graph
function crawlPages() {
  const pages = {};
  pages['/crawl/index.html'] = `<!doctype html><html><head><title>Crawl Hub</title></head><body><main><h1>Crawl Test Hub</h1><p>This is the starting page. It links to all test pages.</p>`;
  for (let i = 1; i <= 20; i++) {
    pages['/crawl/index.html'] += `<a href="/crawl/p${i}.html">Page ${i}</a> `;
  }
  pages['/crawl/index.html'] += `</main></body></html>`;

  for (let i = 1; i <= 20; i++) {
    let links = '';
    // Each page links to 2-3 other pages
    const targets = [((i % 20) + 1), ((i + 5) % 20 || 20), ((i + 10) % 20 || 20)];
    targets.forEach(t => { if (t !== i) links += `<a href="/crawl/p${t}.html">Link to ${t}</a> `; });
    pages[`/crawl/p${i}.html`] = `<!doctype html><html><head><title>Crawl Page ${i}</title></head><body><main><h1>Page ${i}</h1><p>This is crawl test page ${i}. It has unique content for page ${i} including text that can be verified. The content is deliberately different from other pages to test crawl accuracy. Page ${i} content block ${i}.</p>${links}</main></body></html>`;
  }
  return pages;
}

// Serve everything
const crawl = crawlPages();
const server = http.createServer((req, res) => {
  const url = req.url.split('?')[0];

  if (url === '/deep.html') return res.end(deepPage(500), 'utf8');
  if (url === '/tables.html') return res.end(tablesPage(), 'utf8');
  if (url === '/multilang.html') return res.end(multilangPage(), 'utf8');
  if (url === '/js-heavy.html') return res.end(jsHeavyPage(), 'utf8');
  if (url === '/meta.html') return res.end(metaPage(), 'utf8');

  // Crawl pages
  if (crawl[url]) return res.end(crawl[url], 'utf8');

  // PDF fixtures
  const pdfPath = path.join(DIR, url);
  if (url.startsWith('/pdf/') && fs.existsSync(pdfPath)) {
    res.setHeader('content-type', 'application/pdf');
    return res.end(fs.readFileSync(pdfPath));
  }

  // Default
  res.setHeader('content-type', 'text/html');
  res.end('<!doctype html><html><body><h1>Test Server</h1></body></html>');
});

server.listen(PORT, '127.0.0.1', () => {
  console.log(`Complex fixture server on http://127.0.0.1:${PORT}`);
  console.log(`  /deep.html         - 500-level nested divs`);
  console.log(`  /tables.html       - rowspan/colspan/nested tables`);
  console.log(`  /multilang.html    - 6 languages + emoji`);
  console.log(`  /js-heavy.html     - 100 JS-rendered items`);
  console.log(`  /meta.html         - 20+ meta tags`);
  console.log(`  /crawl/index.html  - 20-page crawl graph`);
  console.log(`  /pdf/*.pdf         - PDF fixtures`);
});
