const fs = require('fs');
const path = require('path');
const os = require('os');
const { createHash, randomUUID } = require('crypto');
const { execFileSync } = require('child_process');

const rootDir = path.resolve(__dirname, '..');
const distDir = path.join(rootDir, 'dist');
const distName = path.basename(distDir);
const tempPrefix = distName + '.tmp-';
const backupPrefix = distName + '.bak-';
const ownerPrefix = '.dist-sync-owner-';
const generatedSuffix = /^\d+-\d+-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const legacySuffix = /^\d+-\d+$/;
const lockDir = path.join(rootDir, '.dist-sync.lock');
const windowsSystemDir = path.join(process.env.SystemRoot || 'C:\\Windows', 'System32');
const windowsPowerShell = path.join(windowsSystemDir, 'WindowsPowerShell', 'v1.0', 'powershell.exe');
const windowsReadOptions = {
  encoding: 'utf8', windowsHide: true, timeout: 4000, stdio: ['ignore', 'pipe', 'ignore'],
};

function removeEmptyDirectory(directory) {
  try {
    fs.rmdirSync(directory);
    return true;
  } catch (error) {
    if (['ENOENT', 'ENOTEMPTY', 'EEXIST'].includes(error.code)) return false;
    throw error;
  }
}

function processIsRunning(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    if (error.code === 'ESRCH') return false;
    // 无权限确认进程时保留锁，不能把另一个构建当成已退出。
    return true;
  }
}

function windowsProcessStart(pid) {
  if (process.platform !== 'win32' || !Number.isSafeInteger(pid) || pid <= 0 || pid > 0xffffffff) {
    return null;
  }
  try {
    const command = `(Get-Process -Id ${pid} -ErrorAction Stop).StartTime.ToFileTimeUtc().ToString([Globalization.CultureInfo]::InvariantCulture)`;
    const start = execFileSync(windowsPowerShell,
      ['-NoProfile', '-NonInteractive', '-Command', command], windowsReadOptions).trim();
    return /^\d{15,19}$/.test(start) ? start : null;
  } catch {
    return null;
  }
}

function syncHostTag() {
  const host = createHash('sha256').update(os.hostname().trim().toLowerCase());
  if (process.platform === 'win32') {
    try {
      // 同名的 Windows 电脑也应产生不同标记，注册表标识仅在本机用于计算摘要。
      const output = execFileSync(path.join(windowsSystemDir, 'reg.exe'),
        ['query', 'HKLM\\SOFTWARE\\Microsoft\\Cryptography', '/v', 'MachineGuid', '/reg:64'],
        windowsReadOptions);
      const machine = /\bREG_SZ\s+([a-f0-9-]{36})\s*$/im.exec(output)?.[1];
      if (machine) host.update('\0' + machine.toLowerCase());
    } catch {
    }
  }
  return host.digest('hex').slice(0, 32);
}

function legacyLockIsLocal() {
  if (process.platform !== 'win32') return true;
  try {
    const absolute = fs.realpathSync(rootDir);
    const plain = absolute.startsWith('\\\\?\\') ? absolute.slice(4) : absolute;
    const drive = /^[a-z]:[\\/]/i.exec(plain)?.[0].slice(0, 2);
    if (!drive) return false;
    // 映射盘和 UNC 都可能由另一台电脑持有旧版锁，不能用本机 PID 回收。
    const command = "[IO.DriveInfo]::new('" + drive + "').DriveType.ToString()";
    const kind = execFileSync(windowsPowerShell,
      ['-NoProfile', '-NonInteractive', '-Command', command], windowsReadOptions).trim();
    return ['Fixed', 'Removable', 'Ram', 'CDRom'].includes(kind);
  } catch {
    return false;
  }
}

function ownerIsRunning(pid, recordedStart, ownerDirectory) {
  if (!processIsRunning(pid)) return false;
  const currentStart = windowsProcessStart(pid);
  if (!currentStart) return true;
  if (recordedStart) return recordedStart === currentStart;
  try {
    // 旧版锁没有进程创建时间，只有当前进程明确晚于目录创建时才回收。
    const birthTime = fs.statSync(ownerDirectory).birthtimeMs;
    const startedAt = Number((BigInt(currentStart) - 116444736000000000n) / 10000n);
    return !birthTime || startedAt <= birthTime + 2000;
  } catch (error) {
    return error.code !== 'ENOENT';
  }
}

function readLockDirectory(directory) {
  try {
    const info = fs.lstatSync(directory, { bigint: true });
    if (!info.isDirectory() || info.isSymbolicLink()
        || path.relative(fs.realpathSync(rootDir), fs.realpathSync(directory)).toLowerCase()
          !== path.basename(directory).toLowerCase()) {
      throw new Error('同步锁必须是当前工作区的普通目录');
    }
    return info;
  } catch (error) {
    if (error.code === 'ENOENT') return null;
    throw error;
  }
}

function isSameLockDirectory(expected) {
  const current = readLockDirectory(lockDir);
  return current && current.dev === expected.dev && current.ino === expected.ino;
}

function removeSyncLock(expected, owner) {
  // 所有者属于已核对的锁目录。换锁后保留新的锁及其标记。
  if (!isSameLockDirectory(expected)) return;
  if (owner && !removeEmptyDirectory(path.join(lockDir, owner))) return;
  if (isSameLockDirectory(expected)) removeEmptyDirectory(lockDir);
}

function acquireSyncLock() {
  const startedAt = windowsProcessStart(process.pid);
  const host = syncHostTag();
  const owner = [process.pid, startedAt, 'h' + host, randomUUID()].filter(Boolean).join('-');
  const pendingDir = path.join(rootDir, '.dist-sync.pending-' + owner);
  fs.mkdirSync(pendingDir);
  try {
    fs.mkdirSync(path.join(pendingDir, owner));
    for (let attempt = 0; attempt < 8; attempt++) {
      const existing = readLockDirectory(lockDir);
      if (!existing) {
        const pending = readLockDirectory(pendingDir);
        try {
          // 先准备非空所有者目录，再原子发布，避免读到没有 PID 的半成品锁。
          fs.renameSync(pendingDir, lockDir);
          return () => removeSyncLock(pending, owner);
        } catch (error) {
          if (!readLockDirectory(lockDir)) throw error;
          continue;
        }
      }
      let owners;
      try {
        owners = fs.readdirSync(lockDir, { withFileTypes: true });
      } catch (error) {
        if (error.code === 'ENOENT') continue;
        throw error;
      }
      if (!isSameLockDirectory(existing)) continue;
      if (!owners.length) {
        removeSyncLock(existing);
        continue;
      }
      const match = owners.length === 1 && owners[0].isDirectory()
        && /^(\d+)-(?:([0-9]{15,19})-)?(?:h([0-9a-f]{32})-)?[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.exec(owners[0].name);
      if (!match) throw new Error('同步锁格式异常，已保留现有 dist 和备份');
      const ownerHost = match[3];
      if (ownerHost ? ownerHost !== host : !legacyLockIsLocal()) {
        throw new Error('另一个前端同步正在运行或留下了远端锁，请在创建锁的电脑上确认状态');
      }
      const ownerDirectory = path.join(lockDir, owners[0].name);
      if (ownerIsRunning(Number(match[1]), match[2], ownerDirectory)) {
        throw new Error('另一个前端同步正在运行，请等它完成后再构建');
      }
      // 只移除已退出进程的空标记。竞争者若已换锁，新锁非空，rmdir 不会删掉它。
      removeSyncLock(existing, owners[0].name);
    }
    throw new Error('前端同步锁竞争过多，请稍后重试');
  } finally {
    if (readLockDirectory(pendingDir)) {
      removeEmptyDirectory(path.join(pendingDir, owner));
      removeEmptyDirectory(pendingDir);
    }
  }
}

const entries = [
  ['index.html', 'index.html'],
  ['js', 'js'],
  ['styles', 'styles'],
  ['assets', 'assets'],
];

function copyEntry(outputDir, sourceRel, targetRel) {
  const source = path.join(rootDir, sourceRel);
  const target = path.join(outputDir, targetRel);

  if (!fs.existsSync(source)) {
    throw new Error(`Missing frontend entry: ${sourceRel}`);
  }

  fs.cpSync(source, target, {
    recursive: true,
    force: true,
    errorOnExist: false,
  });
}

function ownerPath(suffix) {
  return path.join(rootDir, ownerPrefix + suffix);
}

function hasSyncOwner(suffix) {
  if (!generatedSuffix.test(suffix)) return false;
  try {
    const marker = ownerPath(suffix);
    const stat = fs.lstatSync(marker);
    return stat.isFile() && stat.size === suffix.length && fs.readFileSync(marker, 'utf8') === suffix;
  } catch (error) {
    if (error.code !== 'ENOENT') console.warn('[sync-dist] 无法核对目录标记:', error.message);
    return false;
  }
}

function releaseSyncOwner(suffix) {
  if (!hasSyncOwner(suffix)) return;
  try {
    for (const prefix of [tempPrefix, backupPrefix]) {
      // 只有确认目录不存在时才清除标记；回退失败或访问受限时仍需识别备份。
      try {
        fs.lstatSync(path.join(rootDir, prefix + suffix));
        return;
      } catch (error) {
        if (error.code !== 'ENOENT') throw error;
      }
    }
    fs.unlinkSync(ownerPath(suffix));
  } catch (error) {
    if (error.code !== 'ENOENT') console.warn('[sync-dist] 无法清理目录标记:', error.message);
  }
}

function listManagedDirectories(prefix, allowLegacyBackup = false) {
  const directories = [];
  for (const entry of fs.readdirSync(rootDir, { withFileTypes: true })) {
    if (!entry.isDirectory() || !entry.name.startsWith(prefix)) {
      continue;
    }
    const suffix = entry.name.slice(prefix.length);
    const owned = hasSyncOwner(suffix);
    if (!owned && !(allowLegacyBackup && legacySuffix.test(suffix))) continue;
    const fullPath = path.join(rootDir, entry.name);
    try {
      directories.push({
        path: fullPath,
        name: entry.name,
        owned,
        modifiedAt: fs.statSync(fullPath).mtimeMs,
      });
    } catch {
    }
  }
  return directories.sort(
    (left, right) => Number(right.owned) - Number(left.owned)
      || right.modifiedAt - left.modifiedAt || right.name.localeCompare(left.name),
  );
}

function isValidFrontendDirectory(directory) {
  try {
    return entries.every(([, targetRel]) => {
      const target = path.join(directory, targetRel);
      const stat = fs.statSync(target);
      return targetRel === 'index.html' ? stat.isFile() : stat.isDirectory();
    });
  } catch {
    return false;
  }
}

function removeDirectoryBestEffort(directory) {
  try {
    const resolved = fs.realpathSync(directory);
    if (path.dirname(resolved) !== fs.realpathSync(rootDir) || !fs.lstatSync(directory).isDirectory()) {
      throw new Error('目录不属于当前构建工作区');
    }
    fs.rmSync(resolved, { recursive: true, force: true });
  } catch (error) {
    if (error.code !== 'ENOENT') console.warn('[sync-dist] 无法清理目录:', directory, error.message);
  }
}

function recoverInterruptedSync() {
  const temporaryDirectories = listManagedDirectories(tempPrefix);
  const backups = listManagedDirectories(backupPrefix, true);
  if (temporaryDirectories.length || backups.length) {
    console.warn(
      '[sync-dist] 检测到上次中断残留: 临时 ' +
        temporaryDirectories.length +
        '，备份 ' +
        backups.length,
    );
  }

  if (fs.existsSync(distDir)) {
    return null;
  }

  const backup = backups.find((entry) => isValidFrontendDirectory(entry.path));
  if (!backup) {
    return null;
  }

  if (backup.owned) {
    fs.renameSync(backup.path, distDir);
  } else {
    // 旧版备份没有标记，只作恢复来源，保留原目录。
    const suffix = process.pid + '-' + Date.now() + '-' + randomUUID();
    const temporary = path.join(rootDir, tempPrefix + suffix);
    fs.writeFileSync(ownerPath(suffix), suffix, { flag: 'wx' });
    try {
      fs.cpSync(backup.path, temporary, { recursive: true, errorOnExist: true, force: false });
      fs.renameSync(temporary, distDir);
    } finally {
      removeDirectoryBestEffort(temporary);
      releaseSyncOwner(suffix);
    }
  }
  console.warn('[sync-dist] 已恢复上次中断前的 dist:', backup.name);
  return distDir;
}

function cleanupManagedDirectories() {
  for (const entry of [
    ...listManagedDirectories(tempPrefix),
    ...listManagedDirectories(backupPrefix),
  ]) {
    removeDirectoryBestEffort(entry.path);
  }
  for (const entry of fs.readdirSync(rootDir, { withFileTypes: true })) {
    if (entry.isFile() && entry.name.startsWith(ownerPrefix)) {
      releaseSyncOwner(entry.name.slice(ownerPrefix.length));
    }
  }
}

function withSyncLock(action) {
  const releaseLock = acquireSyncLock();
  try {
    return action();
  } finally {
    releaseLock();
  }
}

function syncFrontend() {
  return withSyncLock(syncFrontendLocked);
}

function syncFrontendLocked() {
  recoverInterruptedSync();

  const suffix = process.pid + '-' + Date.now() + '-' + randomUUID();
  const tempDir = distDir + '.tmp-' + suffix;
  const backupDir = distDir + '.bak-' + suffix;
  let movedExistingDist = false;

  // 在改名之前落下外部标记，构建中断也能认出本脚本拥有的目录。
  fs.writeFileSync(ownerPath(suffix), suffix, { flag: 'wx' });
  try {
    fs.mkdirSync(tempDir);
    for (const [sourceRel, targetRel] of entries) {
      copyEntry(tempDir, sourceRel, targetRel);
    }

    // 临时目录完整后再替换，复制失败时保留现有构建。
    if (fs.existsSync(distDir)) {
      fs.renameSync(distDir, backupDir);
      movedExistingDist = true;
    }
    fs.renameSync(tempDir, distDir);
    cleanupManagedDirectories();
  } catch (error) {
    let restoreError = null;
    if (movedExistingDist && !fs.existsSync(distDir) && fs.existsSync(backupDir)) {
      try {
        fs.renameSync(backupDir, distDir);
      } catch (caught) {
        restoreError = caught;
      }
    }
    removeDirectoryBestEffort(tempDir);
    if (restoreError) {
      throw new Error(
        '同步失败，恢复旧 dist 也失败: ' + restoreError.message,
        { cause: error },
      );
    }
    throw error;
  } finally {
    releaseSyncOwner(suffix);
  }
}

if (require.main === module) {
  syncFrontend();
  console.log('[sync-dist] frontend copied to ' + path.relative(rootDir, distDir));
}

module.exports = {
  cleanupManagedDirectories: () => withSyncLock(cleanupManagedDirectories),
  isValidFrontendDirectory,
  recoverInterruptedSync: () => withSyncLock(recoverInterruptedSync),
  syncFrontend,
};
