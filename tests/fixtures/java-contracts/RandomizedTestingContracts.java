/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

import java.io.StringWriter;
import java.io.OutputStream;
import java.io.Writer;
import java.lang.reflect.Constructor;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.net.URI;
import java.nio.charset.Charset;
import java.nio.file.FileSystems;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.List;
import java.util.TreeSet;
import java.util.stream.Stream;

/**
 * The Java side of {@code crates/randomizedtesting/src/tests/jdk_oracle.rs}, with
 * randomizedtesting-runner on the class path:
 *
 * <ul>
 *   <li>{@code types}: the public types {@code java.base} exports under {@code java.}, each with its
 *       kind, first public superclass and public interfaces, read by reflection;
 *   <li>{@code assignable <file>}: {@code to TAB from} to {@code Class.isAssignableFrom};
 *   <li>{@code validation}: what {@code Validation.checkThat} throws for the methods below;
 *   <li>{@code decode <file>}: {@code charset TAB buffer TAB immediate TAB hex(,hex)*} written, one
 *       write per element, to a {@code WriterOutputStream}, as the UTF-16 units the writer gets.
 * </ul>
 */
public class RandomizedTestingContracts {
  public static class Subject {
    public static List<Object[]> list() {
      return null;
    }

    public static Object[] array() {
      return null;
    }

    public static Object object() {
      return null;
    }

    public static java.nio.file.Path path() {
      return null;
    }

    public static java.util.ArrayDeque<Object[]> deque() {
      return null;
    }

    public static java.util.Map<String, Object> map() {
      return null;
    }

    public static int primitive() {
      return 0;
    }

    public static void parameters(
        int a, String b, Runnable c, long[] d, String[][] e, List<String> f, Thread.State g) {}
  }

  static boolean pub(Class<?> c) {
    for (; c != null; c = c.getDeclaringClass()) {
      if (!Modifier.isPublic(c.getModifiers()) && !Modifier.isProtected(c.getModifiers())) {
        return false;
      }
    }
    return true;
  }

  static void interfaces(Class<?> of, List<String> out) {
    for (Class<?> i : of.getInterfaces()) {
      if (!pub(i)) {
        interfaces(i, out);
      } else if (!out.contains(i.getName())) {
        out.add(i.getName());
      }
    }
  }

  static void types() throws Exception {
    String root = "/modules/java.base/";
    Path base = FileSystems.getFileSystem(URI.create("jrt:/")).getPath(root + "java");
    TreeSet<String> lines = new TreeSet<>();
    try (Stream<Path> files = Files.walk(base)) {
      for (Path p : (Iterable<Path>) files::iterator) {
        String n = p.toString();
        if (!n.endsWith(".class")) {
          continue;
        }
        n = n.substring(root.length(), n.length() - ".class".length()).replace('/', '.');
        Class<?> c;
        try {
          c = Class.forName(n, false, null);
        } catch (ClassNotFoundException e) {
          continue;
        }
        if (!pub(c) || !Object.class.getModule().isExported(c.getPackageName())) {
          continue;
        }
        String kind = c.isInterface() ? "I" : Modifier.isAbstract(c.getModifiers()) ? "A" : "C";
        List<String> interfaces = new ArrayList<>();
        interfaces(c, interfaces);
        Class<?> s = c.getSuperclass();
        for (; s != null && !pub(s); s = s.getSuperclass()) {
          interfaces(s, interfaces);
        }
        String superclass = s == null || s == Object.class ? "" : s.getName();
        lines.add(String.join("\t", n, kind, superclass, String.join(",", interfaces)));
      }
    }
    lines.forEach(System.out::println);
  }

  static void validate(String method, String check, Class<?> type, Object argument)
      throws Exception {
    Class<?> validation = Class.forName("com.carrotsearch.randomizedtesting.Validation");
    Method m = null;
    for (Method candidate : Subject.class.getMethods()) {
      if (candidate.getName().equals(method)) {
        m = candidate;
      }
    }
    Method checkThat = validation.getDeclaredMethod("checkThat", Method.class);
    checkThat.setAccessible(true);
    Object checked = checkThat.invoke(null, m);
    Method described = checked.getClass().getDeclaredMethod("describedAs", String.class);
    described.setAccessible(true);
    checked = described.invoke(checked, "D");
    Method has = checked.getClass().getDeclaredMethod(check, type);
    has.setAccessible(true);
    try {
      has.invoke(checked, argument);
      System.out.println("OK");
    } catch (InvocationTargetException e) {
      System.out.println(e.getCause().getClass().getName() + ": " + e.getCause().getMessage());
    }
  }

  static void decode(Path cases) throws Exception {
    Constructor<?> constructor =
        Class.forName("com.carrotsearch.randomizedtesting.WriterOutputStream")
            .getDeclaredConstructor(Writer.class, Charset.class, int.class, boolean.class);
    constructor.setAccessible(true);
    for (String line : Files.readAllLines(cases)) {
      String[] f = line.split("\t", -1);
      StringWriter writer = new StringWriter();
      try (OutputStream out =
          (OutputStream)
              constructor.newInstance(
                  writer,
                  Charset.forName(f[0]),
                  Integer.parseInt(f[1]),
                  Boolean.parseBoolean(f[2]))) {
        for (String part : f[3].split(",", -1)) {
          out.write(HexFormat.of().parseHex(part));
        }
      }
      StringBuilder units = new StringBuilder();
      for (char c : writer.toString().toCharArray()) {
        units.append(String.format("%04X", (int) c));
      }
      System.out.println(units);
    }
  }

  public static void main(String[] args) throws Exception {
    System.out.println(Runtime.version().feature());
    switch (args[0]) {
      case "types" -> types();
      case "assignable" -> {
        for (String line : Files.readAllLines(Path.of(args[1]))) {
          String[] f = line.split("\t", -1);
          System.out.println(
              Class.forName(f[0], false, null).isAssignableFrom(Class.forName(f[1], false, null)));
        }
      }
      case "validation" -> {
        for (String m :
            new String[] {"list", "array", "object", "path", "deque", "map", "primitive"}) {
          validate(m, "hasReturnType", Class.class, Iterable.class);
        }
        validate("parameters", "hasArgsCount", int.class, 0);
        validate("parameters", "hasArgsCount", int.class, 7);
      }
      case "decode" -> decode(Path.of(args[1]));
      default -> throw new IllegalArgumentException(args[0]);
    }
  }
}
