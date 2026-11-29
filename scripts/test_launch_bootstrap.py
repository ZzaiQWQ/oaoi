"""用独立 Java 进程验证清单回退，不启动游戏、不读取真实账号。"""

import argparse
import base64
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[1]
BOOTSTRAP_SOURCE = ROOT / "src-tauri" / "launch-bootstrap" / "ClasspathBootstrap.java"
BOOTSTRAP_CLASS = BOOTSTRAP_SOURCE.with_suffix(".class")
BOOTSTRAP_ENTRY = "org/oaoi/launch/ClasspathBootstrap.class"
BOOTSTRAP_MAIN = "org.oaoi.launch.ClasspathBootstrap"
JDK = None


def run_java_tool(name, arguments, cwd):
    executable = JDK / "bin" / (name + (".exe" if os.name == "nt" else ""))
    return subprocess.run(
        [str(executable), *arguments],
        cwd=cwd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=20,
    )


def manifest_bytes(paths):
    header = ("Class-Path: " + " ".join(path.as_uri() for path in paths)).encode("ascii")
    lines = [b"Manifest-Version: 1.0"]
    # 与启动器相同，折行只作用于已转义的 ASCII URL，保留顺序和特殊文件名。
    while header:
        continuation = b" " if len(lines) > 1 else b""
        length = 70 - len(continuation)
        lines.append(continuation + header[:length])
        header = header[length:]
    return b"\r\n".join(lines) + b"\r\n\r\n"


class LaunchBootstrapTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temporary = tempfile.TemporaryDirectory(prefix="oaoi-launch-bootstrap-")
        cls.directory = Path(cls.temporary.name).resolve()
        cls.classes = cls.directory / "classes"
        cls.classes.mkdir()
        probe_source = cls.directory / "ProbeMain.java"
        probe_source.write_text(
            """package fixture;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Paths;
import java.util.Base64;
public final class ProbeMain {
    public static void main(String[] args) throws Exception {
        String expected = new String(Files.readAllBytes(Paths.get(args[0])), StandardCharsets.UTF_8);
        if (!expected.equals(System.getProperty("java.class.path"))) {
            throw new AssertionError("original classpath was not restored");
        }
        if (args.length > 1 && args[1].equals("throw")) {
            throw new IllegalStateException("bootstrap-root-cause");
        }
        System.out.println("CLASSPATH_OK");
        System.out.println(Base64.getEncoder().encodeToString(Dependency.message().getBytes(StandardCharsets.UTF_8)));
        for (int i = 1; i < args.length; i++) {
            System.out.println(Base64.getEncoder().encodeToString(args[i].getBytes(StandardCharsets.UTF_8)));
        }
    }
}
""",
            encoding="utf-8",
        )
        dependency_source = cls.directory / "Dependency.java"
        dependency_source.write_text(
            'package fixture; public final class Dependency { '
            'public static String message() { return "中文依赖可见"; } }',
            encoding="utf-8",
        )
        wrapper_source = cls.directory / "Launch.java"
        wrapper_source.write_text(
            """package net.minecraft.launchwrapper;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Paths;
import java.util.Base64;
import fixture.Dependency;
public final class Launch {
    public static void main(String[] args) throws Exception {
        URLClassLoader loader = (URLClassLoader) Launch.class.getClassLoader();
        if (loader.getURLs().length != 182
                || !Paths.get(loader.getURLs()[1].toURI()).getFileName().toString().endsWith(" #%.jar")) {
            throw new AssertionError("LaunchWrapper cannot enumerate the original JARs");
        }
        if (Thread.currentThread().getContextClassLoader() != loader) {
            throw new AssertionError("Incorrect context classloader");
        }
        System.out.println("LAUNCHWRAPPER_OK");
        System.out.println(Base64.getEncoder().encodeToString(Dependency.message().getBytes(StandardCharsets.UTF_8)));
    }
}
""",
            encoding="utf-8",
        )
        result = run_java_tool(
            "javac",
            [
                "-J-Duser.language=en", "-J-Duser.country=US", "-Xlint:-options",
                "--release", "8", "-g:none", "-encoding", "UTF-8",
                "-d", str(cls.classes), str(BOOTSTRAP_SOURCE),
                str(probe_source), str(dependency_source), str(wrapper_source),
            ],
            cls.directory,
        )
        if result.returncode:
            cls.tearDownClass()
            raise AssertionError(result.stderr)
        cls.main_jar = cls.directory / "中文探针.jar"
        cls.dependency_jar = cls.directory / "中文依赖😀 #%.jar"
        with zipfile.ZipFile(cls.main_jar, "w") as archive:
            archive.write(cls.classes / "fixture" / "ProbeMain.class", "fixture/ProbeMain.class")
            wrapper_entry = "net/minecraft/launchwrapper/Launch.class"
            archive.write(cls.classes / wrapper_entry, wrapper_entry)
        with zipfile.ZipFile(cls.dependency_jar, "w") as archive:
            archive.write(cls.classes / "fixture" / "Dependency.class", "fixture/Dependency.class")
        cls.paths = [cls.main_jar, cls.dependency_jar] + [
            cls.directory / ("missing-directory-" * 12) / f"library-{index}.jar"
            for index in range(180)
        ]
        cls.classpath = os.pathsep.join(str(path) for path in cls.paths)
        cls.launch_directory = cls.directory / "launch"
        cls.launch_directory.mkdir()
        cls.classpath_file = cls.launch_directory / "classpath.txt"
        cls.classpath_file.write_bytes(cls.classpath.encode("utf-8"))

    @classmethod
    def tearDownClass(cls):
        # 只递归清理由本测试创建的临时目录，先验证真实路径和固定名称前缀。
        resolved = cls.directory.resolve()
        assert resolved.parent == Path(tempfile.gettempdir()).resolve()
        assert resolved.name.startswith("oaoi-launch-bootstrap-")
        cls.temporary.cleanup()

    def make_bootstrap(self, bytecode):
        jar = self.launch_directory / "classpath.jar"
        with zipfile.ZipFile(jar, "w", compression=zipfile.ZIP_STORED) as archive:
            archive.writestr("META-INF/MANIFEST.MF", manifest_bytes(self.paths))
            archive.writestr(BOOTSTRAP_ENTRY, bytecode)
        return jar

    def launch(self, game_args, main_class="fixture.ProbeMain"):
        return run_java_tool(
            "java",
            [
                "-Duser.language=en", "-Duser.country=US", "-Dfile.encoding=UTF-8",
                "-cp", "launch/classpath.jar", BOOTSTRAP_MAIN,
                "launch/classpath.txt", main_class, "launch/classpath.txt",
                *game_args,
            ],
            self.directory,
        )

    def test_packaged_bootstrap_targets_java7_and_fixture_compiles_on_newer_jdk(self):
        # 本机 JDK 可以用 Java 8 编译测试替身，随包引导须能被真实 Java 7 读取。
        for bytecode, expected_major in [
            (BOOTSTRAP_CLASS.read_bytes(), 51),
            ((self.classes / BOOTSTRAP_ENTRY).read_bytes(), 52),
        ]:
            self.assertEqual(bytecode[:4], b"\xca\xfe\xba\xbe")
            self.assertEqual(int.from_bytes(bytecode[6:8], "big"), expected_major)

    def test_full_classpath_dependency_and_arguments_survive_manifest_fallback(self):
        game_args = ["--accessToken", "fake-token-never-persist", "--username", "中文 用户#", "", 'a"b\\', "@literal"]
        self.assertGreater(len(self.classpath.encode("utf-16-le")) // 2, 32767)
        # 分别验证随包字节码和由当前源码重编译的版本，避免只测试测试替身。
        for label, bytecode in [
            ("packaged", BOOTSTRAP_CLASS.read_bytes()),
            ("source", (self.classes / BOOTSTRAP_ENTRY).read_bytes()),
        ]:
            with self.subTest(bytecode=label):
                jar = self.make_bootstrap(bytecode)
                result = self.launch(game_args)
                self.assertEqual(result.returncode, 0, result.stderr)
                lines = result.stdout.splitlines()
                self.assertEqual(lines[0], "CLASSPATH_OK")
                self.assertEqual(base64.b64decode(lines[1]).decode("utf-8"), "中文依赖可见")
                self.assertEqual([base64.b64decode(line).decode("utf-8") for line in lines[2:]], game_args)
                for runtime_file in [jar, self.classpath_file]:
                    self.assertNotIn(b"fake-token-never-persist", runtime_file.read_bytes())

    def test_original_main_exception_is_not_wrapped(self):
        self.make_bootstrap(BOOTSTRAP_CLASS.read_bytes())
        result = self.launch(["throw"])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("java.lang.IllegalStateException: bootstrap-root-cause", result.stderr)
        self.assertNotIn("InvocationTargetException", result.stderr)

    def test_launchwrapper_can_enumerate_each_original_jar(self):
        self.make_bootstrap(BOOTSTRAP_CLASS.read_bytes())
        result = self.launch([], "net.minecraft.launchwrapper.Launch")
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = result.stdout.splitlines()
        self.assertEqual(lines[0], "LAUNCHWRAPPER_OK")
        self.assertEqual(base64.b64decode(lines[1]).decode("utf-8"), "中文依赖可见")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jdk", type=Path, default=os.environ.get("JAVA_HOME"))
    arguments, remaining = parser.parse_known_args()
    if arguments.jdk is None:
        parser.error("请通过 --jdk 指定测试用 JDK 目录")
    JDK = arguments.jdk.resolve()
    unittest.main(argv=[__file__, *remaining])
