import os
from contextlib import contextmanager


@contextmanager
def claim_output_lock(output_path):
    # 锁文件保留原路径，进程退出时由系统释放锁，避免有等待者时更换锁文件。
    with open(os.fspath(output_path) + ".lock", "a+b") as lock_file:
        try:
            if os.name == "nt":
                import msvcrt

                lock_file.seek(0)
                msvcrt.locking(lock_file.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl

                fcntl.flock(lock_file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as error:
            raise RuntimeError(f"无法取得输出锁，请等同一任务结束后重试：{output_path}") from error
        yield
