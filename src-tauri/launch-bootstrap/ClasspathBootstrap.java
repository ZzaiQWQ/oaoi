package org.oaoi.launch;

import java.io.File;
import java.lang.reflect.InvocationTargetException;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Paths;
import java.util.Arrays;
import java.util.regex.Pattern;

/**
 * 为清单类路径回退恢复 Knot 属性和旧 LaunchWrapper 的 JAR 列表，支持 Java 7。
 * 更新字节码：使用 JDK 17 的 javac --release 7 -g:none -encoding UTF-8 ClasspathBootstrap.java
 */
public final class ClasspathBootstrap {
    private ClasspathBootstrap() {}

    public static void main(String[] args) throws Throwable {
        if (args.length < 2) {
            throw new IllegalArgumentException("启动引导缺少类路径文件或主类");
        }
        String classpath = new String(Files.readAllBytes(Paths.get(args[0])), StandardCharsets.UTF_8);
        // Knot 枚举类路径属性，旧 Forge 枚举类加载器的 URL。
        System.setProperty("java.class.path", classpath);
        ClassLoader loader = ClassLoader.getSystemClassLoader();
        if ("net.minecraft.launchwrapper.Launch".equals(args[1])) {
            String[] paths = classpath.split(Pattern.quote(File.pathSeparator));
            URL[] urls = new URL[paths.length];
            for (int i = 0; i < paths.length; i++) {
                urls[i] = Paths.get(paths[i]).toUri().toURL();
            }
            // 为 LaunchWrapper 提供完整的原始库列表。
            loader = new URLClassLoader(urls, loader.getParent());
            Thread.currentThread().setContextClassLoader(loader);
        }
        Class<?> mainClass = Class.forName(args[1], true, loader);
        try {
            mainClass.getMethod("main", String[].class)
                    .invoke(null, (Object) Arrays.copyOfRange(args, 2, args.length));
        } catch (InvocationTargetException error) {
            throw error.getCause();
        }
    }
}
