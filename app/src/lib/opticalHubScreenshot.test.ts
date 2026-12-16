// @ts-nocheck
// 运行：node app/src/lib/opticalHubScreenshot.test.ts
//
// OpticalHub.tsx 不能直接在 Node 下 import（JSX/React/CSS 依赖），因此用 TypeScript AST
// 提取其中自包含的纯文件名函数 `screenshotFileName` 做离线断言（不启动 UI/播放器）。
// 生产 app 的 tsconfig 不包含 Node 类型（`@ts-nocheck` 仅作用于本测试文件）。
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import ts from "typescript";

const sourcePath = fileURLToPath(new URL("../components/OpticalHub.tsx", import.meta.url));
const source = readFileSync(sourcePath, "utf8");
const sourceFile = ts.createSourceFile(
  sourcePath,
  source,
  ts.ScriptTarget.Latest,
  true,
  ts.ScriptKind.TSX,
);

const declaration = sourceFile.statements.find(
  (statement) =>
    ts.isFunctionDeclaration(statement) && statement.name?.text === "screenshotFileName",
);
if (declaration === undefined) {
  throw new Error("OpticalHub.tsx 中未找到 screenshotFileName 函数");
}

const emitted = ts.transpileModule(declaration.getText(sourceFile), {
  compilerOptions: {
    target: ts.ScriptTarget.ES2020,
    module: ts.ModuleKind.CommonJS,
  },
}).outputText;
const screenshotFileName = new Function(
  `${emitted}\nreturn screenshotFileName;`,
)();

let checks = 0;

function eq(actual, expected, name) {
  checks += 1;
  if (actual !== expected) {
    throw new Error(`${name}，预期 ${JSON.stringify(expected)}，实际 ${JSON.stringify(actual)}`);
  }
}

function ok(value, name) {
  checks += 1;
  if (!value) throw new Error(name);
}

const at = new Date(2026, 11, 11, 21, 30, 5, 42);
const first = screenshotFileName(at, 1);
const second = screenshotFileName(at, 2);
const third = screenshotFileName(at, 3);

eq(first, "blushift-20261211-213005-042-001.png", "毫秒 + 序号进入文件名");
ok(first !== second, "同一时刻不同序号必须生成不同文件名");
ok(second !== third, "连续序号必须持续区分");
ok(
  screenshotFileName(new Date(2026, 11, 11, 21, 30, 5, 43), 1) !== first,
  "同秒不同毫秒也必须生成不同文件名",
);
ok(
  screenshotFileName(new Date(2026, 11, 11, 21, 30, 5, 42), 1000).endsWith("-1000.png"),
  "序号超过三位不截断",
);
ok(!/[\\/:*?"<>|]/.test(first), "文件名不含 Windows 非法字符（不含目录分隔符/冒号）");
ok(first.endsWith(".png"), "截图扩展名保持 .png");

console.log(`[ok] opticalHubScreenshot：${checks} 项断言全部通过`);
