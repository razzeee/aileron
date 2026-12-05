import { execFileSync } from 'node:child_process';
import { statSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { visit } from 'unist-util-visit';

const root = new URL('../', import.meta.url);
const portalCommit = execFileSync('git', ['rev-parse', 'HEAD:xdg-desktop-portal'], {
  cwd: root, encoding: 'utf8',
}).trim();

export function docsHeadings() {
  return (tree) => {
    if (tree.children[0]?.type === 'heading' && tree.children[0].depth === 1) {
      tree.children.shift();
    }
    visit(tree, 'heading', (heading) => {
      const last = heading.children.at(-1);
      if (last?.type !== 'text') return;
      const anchor = last.value.match(/ \{#([\w-]+)\}$/);
      if (anchor) {
        last.value = last.value.slice(0, -anchor[0].length);
        heading.data = { hProperties: { id: anchor[1] } };
      }
    });
  };
}

export function docsLinks({ base }) {
  return (tree) => {
    visit(tree, 'element', ({ tagName, properties }) => {
      if (tagName === 'img' && properties.src?.startsWith('images/')) {
        properties.src = `${base}/${properties.src}`;
      }
      if (tagName !== 'a' || typeof properties.href !== 'string') return;
      const [path, fragment] = properties.href.split('#');
      const hash = fragment ? `#${fragment}` : '';
      if (/^[\w-]+\.md$/.test(path)) {
        statSync(new URL(`docs/${path}`, root));
        const slug = path === 'index.md' ? '' : `${path.slice(0, -3)}/`;
        properties.href = `${base}/${slug}${hash}`;
      } else if (path.startsWith('../')) {
        const target = path.slice(3);
        const kind = statSync(fileURLToPath(new URL(target, root))).isDirectory() ? 'tree' : 'blob';
        const portal = 'xdg-desktop-portal/';
        properties.href = target.startsWith(portal)
          ? `https://github.com/razzeee/xdg-desktop-portal/${kind}/${portalCommit}/${target.slice(portal.length)}${hash}`
          : `https://github.com/razzeee/aileron/${kind}/main/${target}${hash}`;
      }
    });
  };
}
