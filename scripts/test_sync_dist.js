const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');

const source = fs.readFileSync(path.join(__dirname, 'sync_dist.js'), 'utf8');

function fixture(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'oaoi-sync-lock-'));
  t.after(() => {
    // 清理范围只允许本用例创建的系统临时目录。
    assert.equal(path.dirname(fs.realpathSync(root)), fs.realpathSync(os.tmpdir()));
    assert.ok(path.basename(root).startsWith('oaoi-sync-lock-'));
    fs.rmSync(root, { recursive: true, force: true });
  });
  fs.writeFileSync(path.join(root, 'index.html'), '新版页面', 'utf8');
  for (const name of ['js', 'styles', 'assets']) {
    fs.mkdirSync(path.join(root, name));
    fs.writeFileSync(path.join(root, name, 'entry.txt'), name, 'utf8');
  }
  return root;
}

function loadSync(root, pid, overrides = {}, alive = new Set([pid]), processStarts = null, windows = {}) {
  const context = {
    __dirname: path.join(root, 'scripts'),
    module: { exports: {} },
    console: { log() {}, warn() {} },
    process: {
      pid,
      platform: processStarts ? 'win32' : 'linux',
      env: {},
      kill(other) {
        if (!alive.has(other)) throw Object.assign(new Error('已退出'), { code: 'ESRCH' });
      },
    },
    require(name) {
      if (name === 'fs') return { ...fs, ...overrides };
      if (name === 'child_process' && processStarts) {
        return { execFileSync(_file, args) {
          if (args.includes('MachineGuid')) return 'MachineGuid    REG_SZ    ' + (windows.guid || '');
          if (args.at(-1).includes('DriveType')) return windows.driveType || 'Fixed';
          const processId = Number(/-Id (\d+)/.exec(args.at(-1))[1]);
          return processStarts.get(processId) || '';
        } };
      }
      return require(name);
    },
  };
  vm.runInNewContext(source, context, { filename: 'sync_dist.js' });
  return context.module.exports;
}

for (const phase of ['copy', 'commit']) {
  test(`并发同步在${phase}阶段不能删除正在使用的目录`, t => {
    const root = fixture(t);
    fs.mkdirSync(path.join(root, 'dist'));
    fs.writeFileSync(path.join(root, 'dist', 'old.txt'), '旧构建', 'utf8');
    const alive = new Set([1101, 1102]);
    const second = loadSync(root, 1102, {}, alive);
    let attempted = false;
    const competingBuild = () => {
      if (attempted) return;
      attempted = true;
      assert.throws(() => second.syncFrontend(), /另一个前端同步正在运行/);
      assert.throws(() => second.cleanupManagedDirectories(), /另一个前端同步正在运行/);
    };
    const first = loadSync(root, 1101, {
      cpSync(from, to, options) {
        if (phase === 'copy') competingBuild();
        fs.cpSync(from, to, options);
      },
      renameSync(from, to) {
        fs.renameSync(from, to);
        if (phase === 'commit' && from === path.join(root, 'dist')) competingBuild();
      },
    }, alive);
    first.syncFrontend();
    assert.ok(attempted);
    assert.equal(fs.readFileSync(path.join(root, 'dist', 'index.html'), 'utf8'), '新版页面');
    assert.ok(!fs.existsSync(path.join(root, '.dist-sync.lock')));
    second.syncFrontend();
  });
}

test('提交失败恢复旧构建并释放锁，下一次同步可重试', t => {
  const root = fixture(t);
  const dist = path.join(root, 'dist');
  fs.mkdirSync(dist);
  fs.writeFileSync(path.join(dist, 'old.txt'), '不可丢失', 'utf8');
  const failing = loadSync(root, 1201, {
    renameSync(from, to) {
      if (path.basename(from).startsWith('dist.tmp-')) {
        throw Object.assign(new Error('模拟提交失败'), { code: 'EACCES' });
      }
      fs.renameSync(from, to);
    },
  });
  assert.throws(() => failing.syncFrontend(), /模拟提交失败/);
  assert.equal(fs.readFileSync(path.join(dist, 'old.txt'), 'utf8'), '不可丢失');
  assert.ok(!fs.existsSync(path.join(root, '.dist-sync.lock')));
  loadSync(root, 1202).syncFrontend();
  assert.ok(fs.existsSync(path.join(dist, 'index.html')));
});

test('提交和回退都失败后仍可识别暂时无法访问的旧构建', t => {
  const root = fixture(t);
  const dist = path.join(root, 'dist');
  fs.mkdirSync(dist);
  for (const name of ['index.html', 'js', 'styles', 'assets']) {
    fs.cpSync(path.join(root, name), path.join(dist, name), { recursive: true });
  }
  fs.writeFileSync(path.join(dist, 'index.html'), '旧构建', 'utf8');
  let rollbackFailed = false;
  const isBackup = file => path.basename(file).startsWith('dist.bak-');
  const inaccessible = () => Object.assign(new Error('备份暂不可访问'), { code: 'EACCES' });
  const failing = loadSync(root, 1201, {
    renameSync(from, to) {
      if (path.basename(from).startsWith('dist.tmp-')) throw new Error('模拟提交失败');
      if (isBackup(from)) {
        rollbackFailed = true;
        throw inaccessible();
      }
      fs.renameSync(from, to);
    },
    existsSync(file) {
      return !(rollbackFailed && isBackup(file)) && fs.existsSync(file);
    },
    lstatSync(file, options) {
      if (rollbackFailed && isBackup(file)) throw inaccessible();
      return fs.lstatSync(file, options);
    },
  });
  assert.throws(() => failing.syncFrontend(), /恢复旧 dist 也失败/);
  assert.equal(fs.existsSync(dist), false);
  assert.ok(fs.readdirSync(root).some(name => name.startsWith('.dist-sync-owner-')));
  assert.equal(loadSync(root, 1202).recoverInterruptedSync(), dist);
  assert.equal(fs.readFileSync(path.join(dist, 'index.html'), 'utf8'), '旧构建');
});

test('同步和恢复只清理有本脚本标记的目录', t => {
  const root = fixture(t);
  const manual = path.join(root, 'dist.bak-manual');
  const legacy = path.join(root, 'dist.bak-1200-1');
  for (const backup of [manual, legacy]) {
    fs.mkdirSync(backup);
    for (const name of ['index.html', 'js', 'styles', 'assets']) {
      fs.cpSync(path.join(root, name), path.join(backup, name), { recursive: true });
    }
  }
  const sync = loadSync(root, 1201);
  sync.syncFrontend();
  assert.ok(fs.existsSync(manual));
  assert.ok(fs.existsSync(legacy));
  assert.ok(fs.readdirSync(root).every(name => !name.startsWith('.dist-sync-owner-')));
});

test('已退出进程留下的锁允许恢复中断构建', t => {
  const root = fixture(t);
  const lock = path.join(root, '.dist-sync.lock');
  fs.mkdirSync(lock);
  fs.mkdirSync(path.join(lock, '1300-11111111-1111-4111-8111-111111111111'));
  const backup = path.join(root, 'dist.bak-1300-1');
  fs.mkdirSync(backup);
  for (const name of ['index.html', 'js', 'styles', 'assets']) {
    fs.cpSync(path.join(root, name), path.join(backup, name), { recursive: true });
  }
  const next = loadSync(root, 1301);
  assert.equal(next.recoverInterruptedSync(), path.join(root, 'dist'));
  next.syncFrontend();
  assert.ok(fs.existsSync(path.join(root, 'dist', 'index.html')));
  assert.ok(!fs.existsSync(lock));
});

test('同步锁按 PID 和创建时间区分已退出的进程', t => {
  const root = fixture(t);
  const lock = path.join(root, '.dist-sync.lock');
  fs.mkdirSync(lock);
  fs.mkdirSync(path.join(lock, '1300-134000000000000000-11111111-1111-4111-8111-111111111111'));
  const alive = new Set([1300, 1301]);
  const starts = new Map([[1300, '134000000000000000'], [1301, '134000000000001000']]);
  const sync = loadSync(root, 1301, {}, alive, starts);
  assert.throws(() => sync.syncFrontend(), /另一个前端同步正在运行/);
  starts.set(1300, '134000000000000001');
  sync.syncFrontend();
  assert.ok(fs.existsSync(path.join(root, 'dist', 'index.html')));
  assert.ok(!fs.existsSync(lock));
});

test('另一台 Windows 电脑不能凭本机 PID 回收共享工作区的同步锁', t => {
  const root = fixture(t);
  const firstPid = 1401;
  const secondPid = 1402;
  const starts = new Map([[firstPid, '134000000000000000'], [secondPid, '134000000000001000']]);
  const otherHost = loadSync(root, secondPid, {}, new Set([secondPid]), starts,
    { guid: '11111111-1111-4111-8111-111111111111' });
  let checked = false;
  const first = loadSync(root, firstPid, {
    cpSync(from, to, options) {
      if (!checked) {
        checked = true;
        assert.throws(() => otherHost.syncFrontend(), /远端锁/);
        assert.throws(() => otherHost.cleanupManagedDirectories(), /远端锁/);
      }
      fs.cpSync(from, to, options);
    },
  }, new Set([firstPid]), starts, { guid: '22222222-2222-4222-8222-222222222222' });
  first.syncFrontend();
  assert.ok(checked);
  assert.ok(!fs.existsSync(path.join(root, '.dist-sync.lock')));
  otherHost.syncFrontend();
  assert.ok(fs.existsSync(path.join(root, 'dist', 'index.html')));
});

test('共享盘的旧版锁缺少主机记录时保留原锁', t => {
  const root = fixture(t);
  const owner = path.join(root, '.dist-sync.lock', '1300-11111111-1111-4111-8111-111111111111');
  fs.mkdirSync(owner, { recursive: true });
  const sync = loadSync(root, 1301, {}, new Set([1301]), new Map(), { driveType: 'Network' });
  assert.throws(() => sync.syncFrontend(), /远端锁/);
  assert.ok(fs.existsSync(owner));
});

test('遇到重解析的同步锁时停止，保留现有构建和锁目录', t => {
  const root = fixture(t);
  const lock = path.join(root, '.dist-sync.lock');
  fs.mkdirSync(lock);
  const dist = path.join(root, 'dist');
  fs.mkdirSync(dist);
  fs.writeFileSync(path.join(dist, 'index.html'), '仍在使用的页面', 'utf8');

  const sync = loadSync(root, 1401, {
    lstatSync(candidate, options) {
      if (candidate !== lock) return fs.lstatSync(candidate, options);
      return { isDirectory: () => false, isSymbolicLink: () => true };
    },
    readdirSync(candidate, options) {
      assert.notEqual(candidate, lock);
      return fs.readdirSync(candidate, options);
    },
  });
  assert.throws(() => sync.syncFrontend(), /同步锁必须是当前工作区的普通目录/);
  assert.equal(fs.readFileSync(path.join(dist, 'index.html'), 'utf8'), '仍在使用的页面');
  assert.ok(fs.existsSync(lock));
});

test('释放锁时不移除另一进程刚获得的新锁', t => {
  const root = fixture(t);
  const lock = path.join(root, '.dist-sync.lock');
  const replacementOwner = '1402-22222222-2222-4222-8222-222222222222';
  let replaced = false;
  const first = loadSync(root, 1401, {
    rmdirSync(directory) {
      fs.rmdirSync(directory);
      if (!replaced && path.dirname(directory) === lock && path.basename(directory).startsWith('1401-')) {
        // 模拟另一进程在旧标记移除后，原子接管空锁目录。
        replaced = true;
        fs.mkdirSync(path.join(lock, replacementOwner));
      }
    },
  });
  first.syncFrontend();
  assert.ok(replaced);
  assert.ok(fs.existsSync(path.join(lock, replacementOwner)));
  assert.ok(fs.existsSync(path.join(root, 'dist', 'index.html')));
});
