/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.cluster;

import static glide.TestUtilities.isWindows;

import glide.api.models.configuration.NodeAddress;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.TimeUnit;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/** ValkeyCluster class for managing test clusters */
public class ValkeyCluster implements AutoCloseable {
    private static final Path SCRIPT_FILE =
            Paths.get(System.getProperty("user.dir"))
                    .getParent()
                    .getParent()
                    .resolve("utils")
                    .resolve("cluster_manager.py");

    private static final int START_ATTEMPTS = 2;

    /**
     * Hard cap for one run of cluster_manager.py start. A failing attempt takes ~84 s for the
     * topology wait plus the script's own stop of 6 nodes, so the cap leaves room for a loaded
     * runner.
     */
    private static final long START_ATTEMPT_TIMEOUT_SECONDS = 150;

    /** Bound on the best-effort cluster_manager.py stop run after an attempt is killed. */
    private static final long CLEANUP_TIMEOUT_SECONDS = 30;

    /**
     * Printed early by cluster_manager.py (init_logger), before any server starts: {@code
     * LOG_FILE=<cluster folder>/cluster_manager.log}.
     */
    private static final Pattern LOG_FILE_LINE =
            Pattern.compile("^LOG_FILE=(.*)/cluster_manager\\.log$", Pattern.MULTILINE);

    /**
     * Printed by cluster_manager.py when a node never reports the full topology (an 81 poll x 1 s
     * wait), seen in #7954.
     */
    private static final String TRANSIENT_START_FAILURE =
            "Timeout exceeded trying to wait for server";

    private static String getScriptPath() {
        if (!isWindows()) {
            return SCRIPT_FILE.toString();
        }

        // Use wslpath to convert Windows path to WSL format
        try {
            ProcessBuilder pb =
                    new ProcessBuilder("wsl", "wslpath", "-u", "\"" + SCRIPT_FILE.toString() + "\"");
            pb.redirectErrorStream(true);
            Process process = pb.start();

            StringBuilder output = new StringBuilder();
            try (BufferedReader reader =
                    new BufferedReader(new InputStreamReader(process.getInputStream()))) {
                String line;
                while ((line = reader.readLine()) != null) {
                    output.append(line);
                }
            }

            if (process.waitFor(5, TimeUnit.SECONDS) && process.exitValue() == 0) {
                return output.toString().trim();
            }
        } catch (IOException | InterruptedException e) {
            // Fall back to original path if wslpath fails
        }

        return SCRIPT_FILE.toString();
    }

    /**
     * Runs the cluster start command, retrying once when the script reports that the topology did
     * not converge or when an attempt exceeds its deadline. The script stops the failed cluster
     * before exiting, and on a deadline the cluster is stopped from here, so each attempt starts
     * clean on fresh ports. Any other failure (bad arguments, missing binary) is deterministic and
     * is reported at once.
     *
     * <p>Time per attempt is capped at {@link #START_ATTEMPT_TIMEOUT_SECONDS} plus at most {@link
     * #CLEANUP_TIMEOUT_SECONDS} of cleanup.
     */
    private static String startClusterWithRetries(List<String> command)
            throws IOException, InterruptedException {
        RuntimeException firstFailure = null;
        for (int attempt = 1; attempt <= START_ATTEMPTS; attempt++) {
            ProcessBuilder pb = new ProcessBuilder(command);
            pb.redirectErrorStream(true);
            // Without this, python block-buffers stdout on a pipe and the early LOG_FILE line is
            // not visible if the process has to be killed.
            pb.environment().put("PYTHONUNBUFFERED", "1");
            Process process = pb.start();

            // Drain stdout on a separate thread so the deadline applies even if the script hangs
            // while holding its stdout open.
            StringBuffer output = new StringBuffer();
            Thread reader = new Thread(() -> drain(process, output));
            reader.setDaemon(true);
            reader.start();

            boolean finished = false;
            try {
                finished = process.waitFor(START_ATTEMPT_TIMEOUT_SECONDS, TimeUnit.SECONDS);
            } catch (InterruptedException e) {
                // JUnit @Timeout: do not leave the script or its servers behind.
                killAndStop(command, process, reader, output);
                Thread.currentThread().interrupt();
                throw e;
            }

            RuntimeException failure;
            boolean transientFailure;
            if (!finished) {
                killAndStop(command, process, reader, output);
                failure =
                        new RuntimeException(
                                "Timeout waiting for cluster creation after "
                                        + START_ATTEMPT_TIMEOUT_SECONDS
                                        + " s: "
                                        + output);
                transientFailure = true;
            } else {
                reader.join(5000);
                if (process.exitValue() == 0) {
                    if (firstFailure != null) {
                        System.err.println(
                                "WARNING: cluster start succeeded on attempt "
                                        + attempt
                                        + " after a transient failure: "
                                        + firstFailure.getMessage());
                    }
                    return output.toString();
                }
                failure = new RuntimeException("Failed to create cluster: " + output);
                transientFailure = output.toString().contains(TRANSIENT_START_FAILURE);
            }

            if (firstFailure != null) {
                failure.addSuppressed(firstFailure);
            }
            if (!(attempt < START_ATTEMPTS && transientFailure)) {
                throw failure;
            }
            firstFailure = failure;
            System.err.println(
                    "WARNING: cluster start attempt "
                            + attempt
                            + " failed, retrying: "
                            + failure.getMessage());
        }
        throw new IllegalStateException("unreachable");
    }

    /**
     * Kills the start script, then stops the cluster it was building. destroyForcibly() ends only
     * the python wrapper, so its own cleanup never runs and the daemonized servers would keep
     * running. The cluster folder is parsed from the LOG_FILE line the script prints before it
     * starts any server. Best effort: failures are reported to stderr, not thrown.
     */
    private static void killAndStop(
            List<String> startCommand, Process process, Thread reader, StringBuffer output) {
        process.destroyForcibly();
        try {
            reader.join(5000);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }

        Matcher matcher = LOG_FILE_LINE.matcher(output);
        if (!matcher.find()) {
            System.err.println(
                    "WARNING: no cluster folder in start output, cannot stop leaked cluster");
            return;
        }
        String folder = matcher.group(1);

        int startIndex = startCommand.indexOf("start");
        List<String> stop = new ArrayList<>(startCommand.subList(0, startIndex));
        stop.add("stop");
        stop.add("--cluster-folder");
        stop.add(folder);

        Process stopProcess = null;
        try {
            ProcessBuilder pb = new ProcessBuilder(stop);
            // Output is only logging; discard it so the pipe never fills up.
            pb.redirectErrorStream(true);
            pb.redirectOutput(ProcessBuilder.Redirect.DISCARD);
            stopProcess = pb.start();
            if (!stopProcess.waitFor(CLEANUP_TIMEOUT_SECONDS, TimeUnit.SECONDS)) {
                System.err.println("WARNING: timed out stopping leaked cluster " + folder);
            }
        } catch (IOException e) {
            System.err.println("WARNING: failed to stop leaked cluster " + folder + ": " + e);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        } finally {
            if (stopProcess != null) {
                stopProcess.destroyForcibly();
            }
        }
    }

    private static void drain(Process process, StringBuffer output) {
        try (BufferedReader reader =
                new BufferedReader(new InputStreamReader(process.getInputStream()))) {
            String line;
            while ((line = reader.readLine()) != null) {
                output.append(line).append("\n");
            }
        } catch (IOException ignored) {
            // The stream is closed when the process is destroyed.
        }
    }

    private boolean tls = false;
    private String clusterFolder;
    private List<NodeAddress> nodesAddr;

    /**
     * Creates a new ValkeyCluster instance
     *
     * @param tls Whether to use TLS
     * @param clusterMode Whether to use cluster mode
     * @param shardCount Number of shards (default 3)
     * @param replicaCount Number of replicas (default 1)
     * @param loadModule Optional list of module paths to load
     * @param addresses Optional list of existing cluster addresses
     */
    public ValkeyCluster(
            boolean tls,
            boolean clusterMode,
            int shardCount,
            int replicaCount,
            List<String> loadModule,
            List<List<String>> addresses)
            throws IOException, InterruptedException {
        this(tls, clusterMode, shardCount, replicaCount, loadModule, addresses, false);
    }

    /**
     * Creates a new ValkeyCluster instance, optionally requiring client certificates for mutual TLS.
     *
     * @param tls Whether to use TLS
     * @param clusterMode Whether to use cluster mode
     * @param shardCount Number of shards (default 3)
     * @param replicaCount Number of replicas (default 1)
     * @param loadModule Optional list of module paths to load
     * @param addresses Optional list of existing cluster addresses
     * @param tlsAuthClients Passes --tls-auth-clients to cluster_manager.py so the server rejects TLS
     *     connections that do not present a valid client certificate.
     */
    public ValkeyCluster(
            boolean tls,
            boolean clusterMode,
            int shardCount,
            int replicaCount,
            List<String> loadModule,
            List<List<String>> addresses,
            boolean tlsAuthClients)
            throws IOException, InterruptedException {

        if (addresses != null && !addresses.isEmpty()) {
            initFromExistingCluster(addresses);
        } else {
            this.tls = tls;
            List<String> command = new ArrayList<>();
            if (isWindows()) {
                command.add("wsl");
            }
            command.add("python3");
            command.add(getScriptPath());

            if (tls) {
                command.add("--tls");
            }

            command.add("start");

            if (clusterMode) {
                command.add("--cluster-mode");
            }

            if (tlsAuthClients) {
                command.add("--tls-auth-clients");
            }

            if (loadModule != null && !loadModule.isEmpty()) {
                for (String module : loadModule) {
                    command.add("--load-module");
                    command.add(module);
                }
            }

            command.add("-n");
            command.add(String.valueOf(shardCount));
            command.add("-r");
            command.add(String.valueOf(replicaCount));

            String output = startClusterWithRetries(command);

            parseClusterScriptStartOutput(output);
        }
    }

    /** Constructor with default values */
    public ValkeyCluster(boolean tls) throws IOException, InterruptedException {
        this(tls, false, 3, 1, null, null);
    }

    private void parseClusterScriptStartOutput(String output) {
        if (!output.contains("CLUSTER_FOLDER") || !output.contains("CLUSTER_NODES")) {
            throw new IllegalArgumentException("Invalid cluster script output");
        }

        for (String line : output.split("\n")) {
            if (line.contains("CLUSTER_FOLDER=")) {
                String[] parts = line.split("CLUSTER_FOLDER=");
                if (parts.length != 2) {
                    throw new IllegalArgumentException("Invalid CLUSTER_FOLDER format");
                }
                this.clusterFolder = parts[1];
            }

            if (line.contains("CLUSTER_NODES=")) {
                this.nodesAddr = new ArrayList<>();
                String[] parts = line.split("CLUSTER_NODES=");
                if (parts.length != 2) {
                    throw new IllegalArgumentException("Invalid CLUSTER_NODES format");
                }

                String[] addresses = parts[1].split(",");
                if (addresses.length == 0) {
                    throw new IllegalArgumentException("No cluster nodes found");
                }

                for (String addr : addresses) {
                    String[] hostPort = addr.split(":");
                    if (hostPort.length != 2) {
                        throw new IllegalArgumentException("Invalid node address format: " + addr);
                    }
                    this.nodesAddr.add(
                            NodeAddress.builder().host(hostPort[0]).port(Integer.parseInt(hostPort[1])).build());
                }
            }
        }
    }

    private void initFromExistingCluster(List<List<String>> addresses) {
        this.tls = false;
        this.clusterFolder = "";
        this.nodesAddr = new ArrayList<>();

        for (List<String> address : addresses) {
            if (address.size() != 2) {
                throw new IllegalArgumentException("Each address must contain host and port");
            }
            this.nodesAddr.add(
                    NodeAddress.builder()
                            .host(address.get(0))
                            .port(Integer.parseInt(address.get(1)))
                            .build());
        }
    }

    /** Gets the list of node addresses in the cluster */
    public List<NodeAddress> getNodesAddr() {
        return nodesAddr;
    }

    /** Gets the cluster folder path */
    public String getClusterFolder() {
        return clusterFolder;
    }

    @Override
    public void close() throws IOException {
        if (clusterFolder != null && !clusterFolder.isEmpty()) {
            List<String> command = new ArrayList<>();
            if (isWindows()) {
                command.add("wsl");
            }
            command.add("python3");
            command.add(getScriptPath());

            if (tls) {
                command.add("--tls");
            }

            command.add("stop");
            command.add("--cluster-folder");
            command.add(clusterFolder);

            ProcessBuilder pb = new ProcessBuilder(command);
            pb.redirectErrorStream(true);
            Process process = pb.start();

            StringBuilder output = new StringBuilder();
            try (BufferedReader reader =
                    new BufferedReader(new InputStreamReader(process.getInputStream()))) {
                String line;
                while ((line = reader.readLine()) != null) {
                    output.append(line).append("\n");
                }
            }

            try {
                if (!process.waitFor(20, TimeUnit.SECONDS)) {
                    process.destroy();
                    throw new IOException("Timeout waiting for cluster shutdown");
                }

                if (process.exitValue() != 0) {
                    throw new IOException("Failed to stop cluster: " + output);
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                throw new IOException("Interrupted while stopping cluster", e);
            }
        }
    }
}
