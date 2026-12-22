#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const SITE_DIR = path.dirname(__filename);
const REPO_ROOT = path.resolve(SITE_DIR, '..');
const DIST_DIR = path.join(SITE_DIR, 'dist');
const ASSETS_DIR = path.join(DIST_DIR, 'assets');
const REPO_BLOB_BASE = 'https://github.com/opentomo/tomo/blob/main/';

const DOC_PAGES = [
  {
    slug: 'lakehouse',
    source: 'docs/LAKEHOUSE.md',
    navLabel: 'Lakehouse & SQL',
    title: 'Open Lakehouse & Multi-Engine SQL Interop',
    description: 'Lance v2.2 schemas, embedded Apache DataFusion SQL, DuckDB, Doris, Parquet, and Arrow IPC interop for Tomo.',
  },
  {
    slug: 'deployment',
    source: 'docs/DEPLOYMENT.md',
    navLabel: 'Deployment',
    title: 'Deployment & Operations Guide',
    description: 'Docker Compose, Kubernetes, Helm v3 OCI chart, OIDC SSO, DIMSE mTLS, and cloud storage operations for Tomo.',
  },
  {
    slug: 'benchmarks',
    source: 'BENCHMARKS.md',
    navLabel: 'Benchmarks',
    title: 'Benchmarks',
    description: 'Storage, streaming WADO-RS, hybrid search, vector KNN, and Python ML DataLoader benchmarks for Tomo.',
  },
  {
    slug: 'security',
    source: 'SECURITY.md',
    navLabel: 'Security',
    title: 'Security Policy',
    description: 'Threat model, authentication, PS3.15 de-identification, and vulnerability reporting for Tomo.',
  },
];

const DOC_SOURCE_TO_SLUG = new Map(
  DOC_PAGES.map((doc) => [path.posix.normalize(doc.source), doc.slug]),
);

function escapeHtml(value) {
  return value
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&#39;');
}

function slugify(text) {
  return text
    .toLowerCase()
    .replace(/`([^`]*)`/g, '$1')
    .replace(/[^a-z0-9\s-]/g, '')
    .trim()
    .replace(/\s+/g, '-')
    .replace(/-+/g, '-');
}

function stripInlineMarkdown(text) {
  return text
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
    .replace(/`([^`]+)`/g, '$1')
    .replace(/\*\*([^*]+)\*\*/g, '$1')
    .replace(/\*([^*]+)\*/g, '$1');
}

function rewriteHref(rawHref, sourceRelPath) {
  const href = rawHref.trim();
  if (
    href === '' ||
    href.startsWith('#') ||
    href.startsWith('http://') ||
    href.startsWith('https://') ||
    href.startsWith('mailto:')
  ) {
    return href;
  }

  const hashIdx = href.indexOf('#');
  const filePart = hashIdx >= 0 ? href.slice(0, hashIdx) : href;
  const hashPart = hashIdx >= 0 ? href.slice(hashIdx) : '';

  const sourceDir = path.posix.dirname(sourceRelPath);
  const resolved = path.posix.normalize(path.posix.join(sourceDir, filePart));

  if (DOC_SOURCE_TO_SLUG.has(resolved)) {
    return `../${DOC_SOURCE_TO_SLUG.get(resolved)}/${hashPart}`;
  }
  return `${REPO_BLOB_BASE}${resolved}${hashPart}`;
}

function renderInline(text, sourceRelPath) {
  // Replace inline code spans with opaque placeholders so bold/italic/links
  // wrapping code spans (e.g., [`src/schema.rs`](../src/schema.rs)) parse cleanly.
  const codeSpans = [];
  const withPlaceholders = text.replace(/`([^`]+)`/g, (_m, code) => {
    const token = `\uE000CODE${codeSpans.length}\uE001`;
    codeSpans.push(`<code>${escapeHtml(code)}</code>`);
    return token;
  });

  let html = escapeHtml(withPlaceholders);
  // Images
  html = html.replace(/!\[([^\]]*)\]\(([^)]+)\)/g, (_m, alt, url) => {
    const safeUrl = escapeHtml(rewriteHref(url, sourceRelPath));
    return `<img src="${safeUrl}" alt="${alt}" loading="lazy" />`;
  });
  // Links
  html = html.replace(/\[([^\]]+)\]\(([^)]+)\)/g, (_m, label, url) => {
    const safeUrl = escapeHtml(rewriteHref(url, sourceRelPath));
    return `<a href="${safeUrl}">${label}</a>`;
  });
  // Bold + italic
  html = html.replace(/\*\*\*([^*]+)\*\*\*/g, '<strong><em>$1</em></strong>');
  html = html.replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>');
  html = html.replace(/(^|[\s(])\*([^*\s][^*]*?)\*(?=[\s).,;:]|$)/g, '$1<em>$2</em>');

  // Restore inline code spans
  return html.replace(/\uE000CODE(\d+)\uE001/g, (_m, idx) => codeSpans[Number(idx)] ?? '');
}

function splitTableRow(line) {
  let trimmed = line.trim();
  if (trimmed.startsWith('|')) trimmed = trimmed.slice(1);
  if (trimmed.endsWith('|')) trimmed = trimmed.slice(0, -1);
  const cells = [];
  let current = '';
  for (let i = 0; i < trimmed.length; i += 1) {
    const ch = trimmed[i];
    if (ch === '\\' && trimmed[i + 1] === '|') {
      current += '|';
      i += 1;
    } else if (ch === '|') {
      cells.push(current.trim());
      current = '';
    } else {
      current += ch;
    }
  }
  cells.push(current.trim());
  return cells;
}

function isTableSeparator(line) {
  const trimmed = line.trim();
  if (!trimmed.includes('|') && !trimmed.includes('-')) return false;
  const cells = splitTableRow(trimmed);
  return cells.length > 0 && cells.every((c) => /^:?-{3,}:?$/.test(c));
}

function getColumnAlignments(separatorLine) {
  return splitTableRow(separatorLine).map((cell) => {
    const left = cell.startsWith(':');
    const right = cell.endsWith(':');
    if (left && right) return 'center';
    if (right) return 'right';
    return 'left';
  });
}

function renderMarkdown(markdown, sourceRelPath) {
  const lines = markdown.replace(/\r\n/g, '\n').split('\n');
  const out = [];
  const toc = [];
  const usedIds = new Map();

  const nextId = (rawHeading) => {
    const base = slugify(stripInlineMarkdown(rawHeading)) || 'section';
    const count = usedIds.get(base) ?? 0;
    usedIds.set(base, count + 1);
    return count === 0 ? base : `${base}-${count}`;
  };

  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    const trimmed = line.trim();

    if (trimmed === '') {
      i += 1;
      continue;
    }

    // Fenced code blocks
    const fenceMatch = line.match(/^(`{3,})([\w.+-]*)/);
    if (fenceMatch) {
      const fence = fenceMatch[1];
      const lang = fenceMatch[2] ? ` class="language-${escapeHtml(fenceMatch[2])}"` : '';
      const codeLines = [];
      i += 1;
      while (i < lines.length && !lines[i].startsWith(fence)) {
        codeLines.push(lines[i]);
        i += 1;
      }
      i += 1;
      out.push(`<pre><code${lang}>${escapeHtml(codeLines.join('\n'))}</code></pre>`);
      continue;
    }

    // Horizontal rule
    if (/^(-{3,}|\*{3,}|_{3,})$/.test(trimmed)) {
      out.push('<hr />');
      i += 1;
      continue;
    }

    // Headings
    const headingMatch = line.match(/^(#{1,4})\s+(.+?)\s*#*\s*$/);
    if (headingMatch) {
      const level = headingMatch[1].length;
      const rawText = headingMatch[2];
      const id = nextId(rawText);
      const rendered = renderInline(rawText, sourceRelPath);
      if (level === 2 || level === 3) {
        toc.push({ level, id, text: stripInlineMarkdown(rawText) });
      }
      out.push(`<h${level} id="${escapeHtml(id)}">${rendered}</h${level}>`);
      i += 1;
      continue;
    }

    // Blockquotes & GitHub callouts
    if (trimmed.startsWith('>')) {
      const quoteLines = [];
      while (i < lines.length && lines[i].trim().startsWith('>')) {
        quoteLines.push(lines[i].trim().replace(/^>\s?/, ''));
        i += 1;
      }
      let calloutClass = '';
      let calloutHeader = '';
      const first = quoteLines[0] ?? '';
      const calloutMatch = first.match(/^\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]$/i);
      if (calloutMatch) {
        const kind = calloutMatch[1].toLowerCase();
        calloutClass = ` class="callout-${kind}"`;
        calloutHeader = `<span class="callout-label">${escapeHtml(kind.toUpperCase())}</span>`;
        quoteLines.shift();
      }
      const bodyParas = quoteLines
        .join('\n')
        .split(/\n{2,}/)
        .map((p) => p.trim())
        .filter(Boolean)
        .map((p) => `<p>${renderInline(p.replace(/\n/g, ' '), sourceRelPath)}</p>`)
        .join('\n');
      out.push(`<blockquote${calloutClass}>${calloutHeader}${bodyParas}</blockquote>`);
      continue;
    }

    // GFM tables
    if (trimmed.includes('|') && i + 1 < lines.length && isTableSeparator(lines[i + 1])) {
      const headers = splitTableRow(line);
      const alignments = getColumnAlignments(lines[i + 1]);
      i += 2;
      const rows = [];
      while (i < lines.length && lines[i].trim().includes('|') && lines[i].trim() !== '') {
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      const thead = headers
        .map((h, idx) => {
          const align = alignments[idx] && alignments[idx] !== 'left' ? ` style="text-align:${alignments[idx]}"` : '';
          return `<th scope="col"${align}>${renderInline(h, sourceRelPath)}</th>`;
        })
        .join('');
      const tbody = rows
        .map((row) => {
          const tds = headers
            .map((_h, idx) => {
              const align = alignments[idx] && alignments[idx] !== 'left' ? ` style="text-align:${alignments[idx]}"` : '';
              return `<td${align}>${renderInline(row[idx] ?? '', sourceRelPath)}</td>`;
            })
            .join('');
          return `<tr>${tds}</tr>`;
        })
        .join('\n');
      out.push(`<div class="table-wrap"><table><thead><tr>${thead}</tr></thead><tbody>${tbody}</tbody></table></div>`);
      continue;
    }

    // Unordered / ordered lists
    const ulMatch = line.match(/^[-*]\s+(.+)/);
    const olMatch = line.match(/^\d+\.\s+(.+)/);
    if (ulMatch || olMatch) {
      const tag = olMatch ? 'ol' : 'ul';
      const itemRegex = olMatch ? /^\s*\d+\.\s+(.+)/ : /^\s*[-*]\s+(.+)/;
      const items = [];
      while (i < lines.length) {
        const current = lines[i];
        if (current.trim() === '') {
          // Stop list at blank line unless next line starts another list item
          if (i + 1 < lines.length && itemRegex.test(lines[i + 1])) {
            i += 1;
            continue;
          }
          break;
        }
        const m = current.match(itemRegex);
        if (m) {
          items.push(m[1]);
          i += 1;
        } else if (current.startsWith('  ') && items.length > 0) {
          items[items.length - 1] += ` ${current.trim()}`;
          i += 1;
        } else {
          break;
        }
      }
      const listHtml = items.map((item) => `<li>${renderInline(item, sourceRelPath)}</li>`).join('\n');
      out.push(`<${tag}>${listHtml}</${tag}>`);
      continue;
    }

    // Paragraph
    const paraLines = [];
    while (i < lines.length) {
      const cur = lines[i];
      const curTrim = cur.trim();
      if (
        curTrim === '' ||
        /^(`{3,})/.test(cur) ||
        /^(#{1,4})\s+/.test(cur) ||
        curTrim.startsWith('>') ||
        /^(-{3,}|\*{3,}|_{3,})$/.test(curTrim) ||
        /^[-*]\s+/.test(cur) ||
        /^\d+\.\s+/.test(cur) ||
        (curTrim.includes('|') && i + 1 < lines.length && isTableSeparator(lines[i + 1]))
      ) {
        break;
      }
      paraLines.push(curTrim);
      i += 1;
    }
    out.push(`<p>${renderInline(paraLines.join(' '), sourceRelPath)}</p>`);
  }

  return { html: out.join('\n\n'), toc };
}

function renderDocPage(doc, contentHtml, toc) {
  const docNavLinks = DOC_PAGES.map((item) => {
    const current = item.slug === doc.slug ? ' aria-current="page"' : '';
    return `<li><a href="../${item.slug}/"${current}>${escapeHtml(item.navLabel)}</a></li>`;
  }).join('\n            ');

  const tocHtml =
    toc.length > 0
      ? `<p class="doc-sidebar-title">On this page</p>
          <ul class="doc-toc-list">
            ${toc
              .map(
                (entry) =>
                  `<li class="toc-h${entry.level}"><a href="#${escapeHtml(entry.id)}">${escapeHtml(entry.text)}</a></li>`,
              )
              .join('\n            ')}
          </ul>`
      : '';

  const editUrl = `${REPO_BLOB_BASE}${doc.source}`;

  return `<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    <meta name="color-scheme" content="light dark" />
    <meta name="theme-color" content="#0b111b" media="(prefers-color-scheme: dark)" />
    <meta name="theme-color" content="#ffffff" media="(prefers-color-scheme: light)" />
    <title>${escapeHtml(doc.title)} | Tomo</title>
    <meta name="description" content="${escapeHtml(doc.description)}" />
    <meta property="og:type" content="article" />
    <meta property="og:site_name" content="Tomo" />
    <meta property="og:title" content="${escapeHtml(doc.title)} | Tomo" />
    <meta property="og:description" content="${escapeHtml(doc.description)}" />
    <meta property="og:image" content="https://opentomo.github.io/tomo/assets/tomo-social-preview.png" />
    <link rel="icon" type="image/svg+xml" href="../../assets/favicon.svg" />
    <link rel="apple-touch-icon" sizes="180x180" href="../../assets/apple-touch-icon.png" />
    <link rel="stylesheet" href="../../styles.css" />
  </head>
  <body>
    <a href="#doc-content" class="skip-link visually-hidden">Skip to documentation content</a>

    <header class="site-header">
      <div class="container header-inner">
        <a class="site-brand" href="../../">
          <img src="../../assets/favicon.svg" alt="" width="30" height="30" />
          <span>Tomo</span>
        </a>
        <nav class="primary-nav" aria-label="Primary">
          <ul>
            <li><a href="../../#features">Features</a></li>
            <li><a href="../../#architecture">Architecture</a></li>
            <li><a href="../../#quickstart">Quickstart</a></li>
            <li><a href="../../#benchmarks">Benchmarks</a></li>
            <li><a href="../lakehouse/" aria-current="page">Docs</a></li>
            <li><a href="https://github.com/opentomo/tomo">GitHub</a></li>
          </ul>
        </nav>
      </div>
    </header>

    <main>
      <div class="container doc-shell">
        <aside class="doc-sidebar" aria-label="Documentation navigation">
          <p class="doc-sidebar-title">Documentation</p>
          <ul class="doc-nav-list">
            ${docNavLinks}
          </ul>
          ${tocHtml}
        </aside>

        <article class="doc-article" id="doc-content" tabindex="-1">
          <div class="doc-meta-bar">
            <span>Source: <code>${escapeHtml(doc.source)}</code></span>
            <a href="${escapeHtml(editUrl)}">View on GitHub →</a>
          </div>
          ${contentHtml}
        </article>
      </div>
    </main>

    <footer class="site-footer">
      <div class="container footer-inner">
        <div>
          <strong>Tomo</strong> · Apache License 2.0
          <p class="footer-disclaimer">
            Research / Non-Diagnostic Use Only: Tomo is an experimental reference implementation. It
            is not FDA-cleared, CE-marked, or intended for primary clinical diagnosis.
          </p>
        </div>
        <ul class="footer-links">
          <li><a href="../../">Home</a></li>
          <li><a href="https://github.com/opentomo/tomo">GitHub</a></li>
          <li><a href="https://github.com/opentomo/tomo/blob/main/CHANGELOG.md">Changelog</a></li>
          <li><a href="https://github.com/opentomo/tomo/blob/main/LICENSE">License</a></li>
        </ul>
      </div>
    </footer>
  </body>
</html>
`;
}

function mustCopyFile(src, dest) {
  if (!fs.existsSync(src)) {
    throw new Error(`Required asset missing: ${src}`);
  }
  fs.mkdirSync(path.dirname(dest), { recursive: true });
  fs.copyFileSync(src, dest);
}

function build() {
  fs.rmSync(DIST_DIR, { recursive: true, force: true });
  fs.mkdirSync(ASSETS_DIR, { recursive: true });

  // Copy static site files
  mustCopyFile(path.join(SITE_DIR, 'index.html'), path.join(DIST_DIR, 'index.html'));
  mustCopyFile(path.join(SITE_DIR, 'styles.css'), path.join(DIST_DIR, 'styles.css'));
  mustCopyFile(path.join(SITE_DIR, 'app.js'), path.join(DIST_DIR, 'app.js'));
  fs.writeFileSync(path.join(DIST_DIR, '.nojekyll'), '');

  // Copy preview & web icons
  mustCopyFile(path.join(REPO_ROOT, 'docs', 'preview.png'), path.join(ASSETS_DIR, 'preview.png'));
  mustCopyFile(path.join(REPO_ROOT, 'web', 'public', 'favicon.svg'), path.join(ASSETS_DIR, 'favicon.svg'));
  mustCopyFile(
    path.join(REPO_ROOT, 'web', 'public', 'apple-touch-icon.png'),
    path.join(ASSETS_DIR, 'apple-touch-icon.png'),
  );

  // Copy all brand assets under docs/assets/
  const brandAssetsDir = path.join(REPO_ROOT, 'docs', 'assets');
  if (!fs.existsSync(brandAssetsDir)) {
    throw new Error(`Required brand assets directory missing: ${brandAssetsDir}`);
  }
  for (const entry of fs.readdirSync(brandAssetsDir)) {
    const src = path.join(brandAssetsDir, entry);
    if (fs.statSync(src).isFile()) {
      mustCopyFile(src, path.join(ASSETS_DIR, entry));
    }
  }

  // Compile repository markdown docs
  for (const doc of DOC_PAGES) {
    const srcPath = path.join(REPO_ROOT, doc.source);
    if (!fs.existsSync(srcPath)) {
      throw new Error(`Required documentation source missing: ${srcPath}`);
    }
    const markdown = fs.readFileSync(srcPath, 'utf8');
    const { html, toc } = renderMarkdown(markdown, doc.source);
    const outDir = path.join(DIST_DIR, 'docs', doc.slug);
    fs.mkdirSync(outDir, { recursive: true });
    fs.writeFileSync(path.join(outDir, 'index.html'), renderDocPage(doc, html, toc));
  }

  console.log(`Built Tomo GitHub Pages site at ${DIST_DIR}`);
}

build();
