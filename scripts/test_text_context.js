const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const root = path.join(__dirname, '..');
const source = fs.readFileSync(path.join(root, 'js/tauri.js'), 'utf8');

class TextControl extends EventTarget {
  constructor(value, normalize = String, selectable = true) {
    super();
    this.normalize = normalize;
    this.value = value;
    this.selectionStart = selectable ? 0 : null;
    this.selectionEnd = selectable ? this.value.length : null;
  }

  get value() { return this.currentValue; }
  set value(value) { this.currentValue = this.normalize(value); }
  focus() { this.focused = true; }

  setRangeText(text, start, end, mode) {
    assert.equal(mode, 'end');
    assert.notEqual(this.selectionStart, null, '无选区输入不能调用 setRangeText');
    this.value = this.value.slice(0, start) + text + this.value.slice(end);
    this.selectionStart = this.selectionEnd = start + text.length;
  }
}

class Input extends TextControl {}
class TextArea extends TextControl {}

function pasteContext(clipboardText = '') {
  const commands = [];
  const context = vm.createContext({
    HTMLInputElement: Input,
    HTMLTextAreaElement: TextArea,
    Event,
    navigator: { clipboard: { async readText() { return clipboardText; } } },
    getReadonlyLogTarget: () => null,
    document: { execCommand(...args) { commands.push(args); } },
  });
  for (const name of ['insertTextAtCursor', 'runTextContextAction']) {
    const declaration = source.match(new RegExp(`^(?:async )?function ${name}\\([\\s\\S]*?^}`, 'm'));
    assert.ok(declaration, `缺少生产函数 ${name}`);
    vm.runInContext(declaration[0], context, { filename: 'js/tauri.js' });
  }
  return { context, commands };
}

function recordEditEvents(target) {
  const events = [];
  for (const type of ['input', 'change']) {
    target.addEventListener(type, event => events.push({ type, bubbles: event.bubbles }));
  }
  return events;
}

const committedEdit = [{ type: 'input', bubbles: true }, { type: 'change', bubbles: true }];

test('菜单粘贴离线玩家名会提交生产设置监听器并刷新侧栏', async () => {
  const { context, commands } = pasteContext('NewName');
  const input = new Input('OldName');
  const events = recordEditEvents(input);
  const values = new Map([['playerName', 'OldName'], ['loginMode', 'offline']]);
  const sidebar = [];
  context.playerNameInput = input;
  context.localStorage = {
    getItem: key => values.get(key) ?? null,
    setItem: (key, value) => values.set(key, value),
  };
  context.updateSidebarPlayer = name => sidebar.push(name);
  const settings = fs.readFileSync(path.join(root, 'js/pages/settings.js'), 'utf8');
  const listener = settings.match(/playerNameInput\.addEventListener\('change', \(\) => \{[\s\S]*?\n    \}\);/);
  assert.ok(listener, '缺少离线玩家名保存监听器');
  vm.runInContext(listener[0], context, { filename: 'js/pages/settings.js' });

  await context.runTextContextAction('paste', input);

  assert.equal(input.value, 'NewName');
  assert.equal(values.get('playerName'), 'NewName');
  assert.deepEqual(sidebar, ['NewName']);
  assert.deepEqual(events, committedEdit);
  assert.deepEqual(commands, []);
});

test('粘贴相同内容只移动光标，不重复保存设置', () => {
  const { context } = pasteContext();
  const input = new Input('SameName');
  const events = recordEditEvents(input);
  context.insertTextAtCursor(input, 'SameName');
  assert.equal(input.value, 'SameName');
  assert.equal(input.selectionStart, input.value.length);
  assert.deepEqual(events, []);
});

test('菜单粘贴遵循选区剩余长度且不会截断代理对', () => {
  const { context } = pasteContext();
  const input = new Input('123456789012345x');
  input.maxLength = 16;
  input.selectionStart = 15;
  input.selectionEnd = 16;
  const events = recordEditEvents(input);
  context.insertTextAtCursor(input, '🎮x');
  assert.equal(input.value, '123456789012345x');
  assert.deepEqual(events, []);
  context.insertTextAtCursor(input, 'yyyy');
  assert.equal(input.value, '123456789012345y');
  assert.deepEqual(events, committedEdit);
});

test('多行输入按选区替换并只提交一次', () => {
  const { context } = pasteContext();
  const input = new TextArea('前缀old后缀');
  input.selectionStart = 2;
  input.selectionEnd = 5;
  const events = recordEditEvents(input);
  context.insertTextAtCursor(input, '第一行\n第二行');
  assert.equal(input.value, '前缀第一行\n第二行后缀');
  assert.deepEqual(events, committedEdit);
});

test('数字框忽略带单位或空白的粘贴，合法数值才提交', () => {
  const { context } = pasteContext();
  const input = new Input('8192', value => /^\d+$/.test(value) ? String(value) : '', false);
  input.type = 'number';
  const events = recordEditEvents(input);
  let persisted = '8192';
  input.addEventListener('change', () => { persisted = input.value; });
  for (const text of ['8192 MB', '不是数字', '   ']) context.insertTextAtCursor(input, text);
  assert.equal(input.value, '8192');
  assert.equal(persisted, '8192');
  assert.deepEqual(events, []);

  context.insertTextAtCursor(input, ' 6144\r\n');
  assert.equal(input.value, '6144');
  assert.equal(persisted, '6144');
  assert.deepEqual(events, committedEdit);
});

test('滑块归一化到原值时不重复应用，值改变时提交归一化结果', () => {
  const { context } = pasteContext();
  const input = new Input('100', value => String(Math.min(100, Math.max(0, Number(value)))), false);
  const events = recordEditEvents(input);
  const applied = [];
  input.addEventListener('change', () => applied.push(input.value));
  context.insertTextAtCursor(input, '999');
  assert.deepEqual(events, []);
  assert.deepEqual(applied, []);
  context.insertTextAtCursor(input, '40');
  assert.deepEqual(events, committedEdit);
  assert.deepEqual(applied, ['40']);
});

test('可编辑文本容器继续使用浏览器的插入命令', () => {
  const { context, commands } = pasteContext();
  context.insertTextAtCursor({}, '文本');
  assert.deepEqual(commands, [['insertText', false, '文本']]);
});
