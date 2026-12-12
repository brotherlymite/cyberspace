// Second half of `npm run build`: tsc has written dist/js. This copies the
// static files next to it and drops compiled files whose source is gone,
// so dist/ holds exactly one build.

import { cpSync, existsSync, readdirSync, rmSync } from 'node:fs';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

const web = join(dirname(fileURLToPath(import.meta.url)), '..');
const dist = join(web, 'dist');
const js = join(dist, 'js');

for (const name of readdirSync(dist)) {
  if (name !== 'js') rmSync(join(dist, name), { recursive: true, force: true });
}

// Compiled files without a source file, left over from an earlier build.
for (const file of readdirSync(js, { recursive: true, withFileTypes: true })) {
  if (!file.isFile()) continue;
  const path = join(file.parentPath, file.name);
  const source = join(web, 'src', relative(js, path)).replace(/\.js$/, '.ts');
  if (!existsSync(source)) rmSync(path);
}

cpSync(join(web, 'index.html'), join(dist, 'index.html'));
cpSync(join(web, 'css'), join(dist, 'css'), { recursive: true });
// Type files are for tsc only.
cpSync(join(web, 'vendor'), join(dist, 'vendor'), {
  recursive: true,
  filter: (src: string) => !src.endsWith('.d.ts'),
});

console.log(`built ${relative(process.cwd(), dist) || 'dist'}`);
