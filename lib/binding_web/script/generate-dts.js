import { readFile, writeFile } from 'node:fs/promises';
import { createBundle } from 'dts-buddy';

for (let ext of ['ts', 'cts']) {
  const output = `web-tree-sitter.d.${ext}`;
  await createBundle({
    project: 'tsconfig.json',
    output,
    modules: {
      'web-tree-sitter': 'src/index.ts'
    },
    compilerOptions: {
      stripInternal: true,
    },
  });

  // TypeScript only recognizes reference directives before the module declaration.
  const declarations = await readFile(output, 'utf8');
  await writeFile(output, `/// <reference lib="esnext.disposable" />\n${declarations}`);

  const mapPath = `${output}.map`;
  const map = JSON.parse(await readFile(mapPath, 'utf8'));
  // Add an unmapped line for the reference directive.
  map.mappings = `;${map.mappings}`;
  await writeFile(mapPath, JSON.stringify(map));
}
