const fs = require('node:fs');
const path = require('node:path');
const gui = path.resolve(__dirname, '../../gui');
const ts = require(path.join(gui, 'node_modules/typescript'));
const destination = path.resolve(__dirname, '../Resources');
const source = fs.readFileSync(path.join(gui, 'src/features/Apps/appCapture.ts'), 'utf8');
const program = ts.createSourceFile('appCapture.ts', source, ts.ScriptTarget.Latest, true);
const runtime = program.statements.find(n => ts.isFunctionDeclaration(n) && n.name?.text === 'appCaptureRuntime');
const { outputText } = ts.transpileModule(runtime.getText(program).replace(/^export /, ''), {
  compilerOptions: { target: ts.ScriptTarget.ES2022, removeComments: true, newLine: ts.NewLineKind.LineFeed },
});
if (!outputText.startsWith('async function appCaptureRuntime(rawParams, env)') || /<\/script|<!--/i.test(outputText)) {
  throw new Error('Unexpected capture function format');
}
const notices = ['@xterm/xterm', '@xterm/addon-search', '@xterm/addon-unicode11', 'katex'].map(name => {
  const dir = path.join(gui, 'node_modules', name);
  const version = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8')).version;
  return `${name} ${version}\n\n${fs.readFileSync(path.join(dir, 'LICENSE'), 'utf8').trim()}\n`;
});
for (const [file, text] of [['appCapture.js', outputText], ['RendererNotices.txt', notices.join('\n')]]) {
  const target = path.join(destination, file);
  if (process.argv.includes('--check')) {
    if (fs.readFileSync(target, 'utf8') !== text) throw new Error(`Regenerate ${file}`);
  } else {
    fs.mkdirSync(destination, { recursive: true });
    fs.writeFileSync(target, text);
  }
}
