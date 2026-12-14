package com.ornek.test;

import io.cucumber.core.cli.Main;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;

import java.io.InputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;

import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * Senaryoları ulak'ın verdiği sırayla, <b>tek JVM'de</b> koşturur (ulak {@code ULAK_SIRA=on}).
 * Test edilen uygulama bir kez açılır ve parçalar arasında kapanmaz.
 *
 * <p>Test projesine tek satır eklenir:
 * <pre>public class SiraliKosucuTest extends divan.destek.SiraliKosucu {}</pre>
 *
 * <p>ulak test komutuna {@code -Dulak.sira.dosya=<dosya>} (her satır bir tag ifadesi, sırayla) ve
 * {@code -Dtest=SiraliKosucuTest} verir; elle denemek için {@code -Dulak.sira=<ifade1>|<ifade2>}. Her ifade için Cucumber ({@code io.cucumber.core.cli.Main}) sırayla, aynı JVM'de çağrılır.
 * Glue ve plugin'ler {@code cucumber.glue} / {@code cucumber.plugin} sistem özelliğinden, yoksa
 * {@code junit-platform.properties}'ten; feature yolu {@code ulak.sira.features} (varsayılan
 * {@code classpath:features}). {@code ulak.sira.tekrar} &gt; 0 ise kalan senaryolar her parçanın hemen
 * ardından o kadar kez yeniden koşar (Allure'da deneme olarak görünür). Projede kendi anında-tekrar
 * mekanizmanız varsa (ör. {@code -Dretry.count} okuyan bir metot) bunu 0 bırakın; aynı JVM'de
 * çalıştığı için sizin mekanizmanız sıralı koşuda da devrededir.
 *
 * <p>{@code ulak.sira} verilmemişse test atlanır (normal {@code mvn test} iki kez koşmasın).
 */
public class SiraliKosucu {

    @Test
    public void sirali() throws Exception {
        List<String> parcalar = new ArrayList<>();
        String dosya = System.getProperty("ulak.sira.dosya", "").trim();
        if (!dosya.isEmpty()) {
            for (String p : Files.readAllLines(Path.of(dosya), java.nio.charset.StandardCharsets.UTF_8)) {
                if (!p.isBlank()) {
                    parcalar.add(p.trim());
                }
            }
        } else {
            for (String p : System.getProperty("ulak.sira", "").split("\\|")) {
                if (!p.isBlank()) {
                    parcalar.add(p.trim());
                }
            }
        }
        Assumptions.assumeFalse(parcalar.isEmpty(), "ulak.sira verilmedi: sıralı koşu atlandı");
        Properties ayar = junitPlatformAyarlari();
        String glue = ozellik("cucumber.glue", ayar);
        String plugin = ozellik("cucumber.plugin", ayar);
        String features = System.getProperty("ulak.sira.features", "classpath:features");
        int tekrar = Integer.parseInt(System.getProperty("ulak.sira.tekrar", "0").trim());
        Path rerunKlasor = Path.of("target", "ulak-sira");
        Files.createDirectories(rerunKlasor);
        ClassLoader cl = Thread.currentThread().getContextClassLoader();

        List<String> kalan = new ArrayList<>();
        for (int i = 0; i < parcalar.size(); i++) {
            String parca = parcalar.get(i);
            System.out.printf("[divan] sıralı koşu %d/%d: %s%n", i + 1, parcalar.size(), parca);
            Path rerun = rerunKlasor.resolve("rerun-" + (i + 1) + ".txt");
            Files.deleteIfExists(rerun);
            List<String> argv = temelArgumanlar(glue, plugin);
            argv.add("--plugin");
            argv.add("rerun:" + rerun);
            argv.add("--tags");
            argv.add(parca);
            argv.add(features);
            byte kod = Main.run(argv.toArray(new String[0]), cl);
            for (int t = 1; kod != 0 && t <= tekrar && Files.exists(rerun) && !Files.readString(rerun).isBlank(); t++) {
                System.out.printf("[divan] parça %d: kalanlar yeniden koşuyor (%d/%d)%n", i + 1, t, tekrar);
                Path sonraki = rerunKlasor.resolve("rerun-" + (i + 1) + "-" + t + ".txt");
                Files.deleteIfExists(sonraki);
                List<String> tekrarArg = temelArgumanlar(glue, plugin);
                tekrarArg.add("--plugin");
                tekrarArg.add("rerun:" + sonraki);
                tekrarArg.add("@" + rerun);
                kod = Main.run(tekrarArg.toArray(new String[0]), cl);
                rerun = sonraki;
            }
            if (kod != 0) {
                kalan.add((i + 1) + ") " + parca);
            }
        }
        assertTrue(kalan.isEmpty(), "Kalan senaryosu olan parçalar: " + String.join(", ", kalan));
    }

    private static List<String> temelArgumanlar(String glue, String plugin) {
        List<String> argv = new ArrayList<>();
        for (String g : bol(glue)) {
            argv.add("--glue");
            argv.add(g);
        }
        for (String p : bol(plugin)) {
            argv.add("--plugin");
            argv.add(p);
        }
        return argv;
    }

    private static List<String> bol(String s) {
        List<String> out = new ArrayList<>();
        if (s != null) {
            for (String x : s.split(",")) {
                if (!x.isBlank()) {
                    out.add(x.trim());
                }
            }
        }
        return out;
    }

    private static String ozellik(String ad, Properties ayar) {
        String v = System.getProperty(ad);
        return v != null && !v.isBlank() ? v : ayar.getProperty(ad, "");
    }

    private static Properties junitPlatformAyarlari() throws Exception {
        Properties p = new Properties();
        try (InputStream in = Thread.currentThread().getContextClassLoader().getResourceAsStream("junit-platform.properties")) {
            if (in != null) {
                p.load(new java.io.InputStreamReader(in, java.nio.charset.StandardCharsets.UTF_8));
            }
        }
        return p;
    }
}
