// Run with node --test app/tests/catalog.test.mjs. Uses the project's TypeScript parser.
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { join, relative } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import ts from "typescript";
import messages from "../src/i18n/messages.json" with { type: "json" };

const root = fileURLToPath(new URL("../src", import.meta.url));
const ideograph = /\p{Script=Han}/u;
const slots = (text) => [...text.matchAll(/\{(\d+)\}/g)].map((match) => Number(match[1])).sort((a, b) => a - b);

test("each UI message has English and Japanese forms with the same slots and error code", () => {
  const source = readFileSync(join(root, "i18n", "messages.json"), "utf8");
  const parsed = ts.parseJsonText("messages.json", source);
  assert.equal(parsed.statements[0].expression.properties.length, Object.keys(messages).length, "duplicate keys");
  for (const [key, forms] of Object.entries(messages)) {
    assert.ok(forms.length === 2 || (forms.length === 3 && key.includes("{0}")), key);
    const code = key.match(/^\[[A-Z][A-Z0-9_]*\]/)?.[0];
    for (const text of forms) {
      assert.ok(typeof text === "string" && text.trim(), key);
      assert.deepEqual(slots(text), slots(key), key);
      if (code) assert.ok(text.startsWith(code), key);
    }
    assert.doesNotMatch(forms[0], ideograph, key);
    assert.doesNotMatch(forms[0], /\(e?s\)/, key);
  }
});

const compared = new Set(["==", "!=", "===", "!=="]);
const stringMethods = new Set(["includes", "startsWith", "endsWith", "indexOf", "lastIndexOf", "split"]);
const trCall = (node) => ts.isCallExpression(node) && ts.isIdentifier(node.expression) && node.expression.text === "tr";
const uiLiteral = (node) => trCall(node) || (ts.isStringLiteralLike(node) && ideograph.test(node.text));

test("UI labels cover all calls, keep stable control values and never determine the next action", () => {
  const problems = [];
  const literals = new Set();
  for (const file of readdirSync(root, { recursive: true })) {
    if (!/\.tsx?$/.test(file) || /\.test\.|\.d\.ts$|^i18n[/\\]/.test(file)) continue;
    const path = join(root, file);
    const doc = ts.createSourceFile(path, readFileSync(path, "utf8"), ts.ScriptTarget.Latest, true);
    function report(node, text) {
      const line = doc.getLineAndCharacterOfPosition(node.getStart(doc)).line + 1;
      problems.push(relative(root, path) + ":" + line + " " + text);
    }
    function requireMessage(node) {
      if (!Object.hasOwn(messages, node.text)) report(node, "missing translation " + node.text);
    }
    function visit(node) {
      const parent = node.parent;
      if (ts.isStringLiteralLike(node)) literals.add(node.text);
      if (trCall(node)) {
        const [source, ...args] = node.arguments;
        if (ts.isStringLiteralLike(source)) {
          requireMessage(source);
          const expected = new Set(slots(source.text));
          if (expected.size !== args.length || args.some((_, i) => !expected.has(i))) {
            report(node, "placeholder count " + source.text);
          }
        }
      }
      if (ts.isCallExpression(node) && ts.isIdentifier(node.expression) && node.expression.text === "labels") {
        let object = node.arguments[0];
        while (ts.isAsExpression(object) || ts.isSatisfiesExpression(object)) object = object.expression;
        if (ts.isObjectLiteralExpression(object)) {
          for (const entry of object.properties) {
            if (ts.isPropertyAssignment(entry) && ts.isStringLiteralLike(entry.initializer) && ideograph.test(entry.initializer.text)) {
              requireMessage(entry.initializer);
            }
          }
        }
      }
      if (ts.isJsxText(node) && ideograph.test(node.text) && !["简体中文", "日本語"].includes(node.text.trim())) {
        report(node, "untranslated interface text " + node.text.trim());
      }
      if (ts.isJsxAttribute(node) && node.initializer) {
        if (ts.isStringLiteralLike(node.initializer) && ideograph.test(node.initializer.text)) {
          report(node, "untranslated attribute " + node.name.getText(doc));
        }
        const attr = node.name.getText(doc);
        const tag = node.parent.parent.tagName.getText(doc);
        if ((attr === "key" || attr === "id" || (attr === "value" && tag === "option")) &&
            ts.isJsxExpression(node.initializer)) {
          const expr = node.initializer.expression;
          if (expr && (trCall(expr) || (ts.isPropertyAccessExpression(expr) && ["label", "title"].includes(expr.name.text)))) {
            report(node, "use a stable ID instead of a display label");
          }
        }
      }
      if (uiLiteral(node) && parent) {
        const equality = ts.isBinaryExpression(parent) && compared.has(parent.operatorToken.getText(doc));
        const search = ts.isCallExpression(parent) && ts.isPropertyAccessExpression(parent.expression) &&
          stringMethods.has(parent.expression.name.text);
        if (equality || search || (ts.isCaseClause(parent) && parent.expression === node)) {
          report(node, "control flow depends on a localized value");
        }
      }
      ts.forEachChild(node, visit);
    }
    visit(doc);
  }
  for (const key of Object.keys(messages)) {
    if (!literals.has(key)) problems.push("unused translation " + key);
  }
  assert.deepEqual(problems, []);
});
