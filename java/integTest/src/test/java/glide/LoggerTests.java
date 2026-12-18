/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import glide.api.logging.Logger;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Scanner;
import java.util.UUID;
import lombok.SneakyThrows;
import org.junit.jupiter.api.Test;

public class LoggerTests {

    private final Logger.Level DEFAULT_TEST_LOG_LEVEL = Logger.Level.WARN;

    @Test
    public void init_logger() {
        Logger.init(DEFAULT_TEST_LOG_LEVEL);
        assertEquals(DEFAULT_TEST_LOG_LEVEL, Logger.getLoggerLevel());
        // The logger is already configured, so calling init again shouldn't modify the log level
        Logger.init(Logger.Level.ERROR);
        assertEquals(DEFAULT_TEST_LOG_LEVEL, Logger.getLoggerLevel());
    }

    @Test
    public void set_logger_config() {
        Logger.setLoggerConfig(Logger.Level.INFO);
        assertEquals(Logger.Level.INFO, Logger.getLoggerLevel());
        // Revert to the default test log level
        Logger.setLoggerConfig(DEFAULT_TEST_LOG_LEVEL);
        assertEquals(DEFAULT_TEST_LOG_LEVEL, Logger.getLoggerLevel());
    }

    @SneakyThrows
    @Test
    public void set_logger_config_rejects_unwritable_path_without_changing_level() {
        Logger.setLoggerConfig(Logger.Level.INFO);
        Path tempDir = Files.createTempDirectory("glide-logger-test-");
        Path blockedFile = tempDir.resolve("regular_file");
        Files.write(blockedFile, "content".getBytes(StandardCharsets.UTF_8));
        String invalidPath = blockedFile.resolve("app.log").toString();
        try {
            assertThrows(
                    IllegalArgumentException.class,
                    () -> Logger.setLoggerConfig(Logger.Level.ERROR, invalidPath));
            assertEquals(Logger.Level.INFO, Logger.getLoggerLevel());
            Logger.log(Logger.Level.INFO, "test", "logging remains available after bad path");
        } finally {
            Logger.setLoggerConfig(DEFAULT_TEST_LOG_LEVEL);
            Files.deleteIfExists(blockedFile);
            Files.deleteIfExists(tempDir);
        }
    }

    @SneakyThrows
    @Test
    public void log_to_file() {
        String logFileIdentifier = UUID.randomUUID().toString();

        String infoIdentifier = "Info";
        String infoMessage = "foo";
        String warnIdentifier = "Warn";
        String warnMessage = "woof";
        String errorIdentifier = "Error";
        String errorMessage = "meow";
        String debugIdentifier = "Debug";
        String debugMessage = "chirp";
        String traceIdentifier = "Trace";
        String traceMessage = "squawk";

        String filename = logFileIdentifier + "log.txt";

        Logger.setLoggerConfig(Logger.Level.INFO, filename);
        Logger.log(Logger.Level.INFO, infoIdentifier, infoMessage);
        Logger.log(Logger.Level.WARN, warnIdentifier, warnMessage);
        Logger.log(Logger.Level.ERROR, errorIdentifier, errorMessage);
        Logger.log(Logger.Level.DEBUG, debugIdentifier, debugMessage);
        Logger.log(Logger.Level.TRACE, traceIdentifier, traceMessage);

        // Test logging with lazily constructed messages
        Logger.log(Logger.Level.INFO, infoIdentifier, () -> infoMessage);
        Logger.log(Logger.Level.WARN, warnIdentifier, () -> warnMessage);
        Logger.log(Logger.Level.ERROR, errorIdentifier, () -> errorMessage);
        Logger.log(Logger.Level.DEBUG, debugIdentifier, () -> debugMessage);
        Logger.log(Logger.Level.TRACE, traceIdentifier, () -> traceMessage);

        File logFolder = new File("glide-logs");

        // Initialize a new logger to force closing of existing files
        String dummyFilename = "dummy.txt";
        Logger.setLoggerConfig(Logger.Level.DEFAULT, dummyFilename);

        File[] logFiles = logFolder.listFiles((dir, name) -> name.startsWith(filename + "."));
        assertNotNull(logFiles);
        File logFile = logFiles[0];
        try (Scanner reader = new Scanner(logFile)) {
            String infoLine = reader.nextLine();
            String warnLine = reader.nextLine();
            String errorLine = reader.nextLine();
            String infoLineLazy = reader.nextLine();
            String warnLineLazy = reader.nextLine();
            String errorLineLazy = reader.nextLine();
            assertFalse(reader.hasNextLine());

            assertTrue(infoLine.contains(infoIdentifier + " - " + infoMessage));
            assertTrue(warnLine.contains(warnIdentifier + " - " + warnMessage));
            assertTrue(errorLine.contains(errorIdentifier + " - " + errorMessage));
            assertTrue(infoLineLazy.contains(infoIdentifier + " - " + infoMessage));
            assertTrue(warnLineLazy.contains(warnIdentifier + " - " + warnMessage));
            assertTrue(errorLineLazy.contains(errorIdentifier + " - " + errorMessage));
        } finally {
            logFile.delete();
            logFolder.delete();
        }
    }
}
