# Developer Guide

This document describes how to set up your development environment to build and test the Valkey GLIDE Java wrapper.

### Development Overview

The Valkey GLIDE Java wrapper consists of both Java and Rust code. Rust bindings for the Java Native Interface are implemented using [jni-rs](https://github.com/jni-rs/jni-rs), and the Java JAR is built using [Gradle](https://github.com/gradle/gradle). The Java and Rust components communicate using the [protobuf](https://github.com/protocolbuffers/protobuf) protocol.

<!-- The build/test/lint commands below are intentionally mirrored in java/AGENTS.md (agent quick-reference). Keep both in sync when they change. -->

### Build from source

**Note:** See the [Troubleshooting](#troubleshooting) section below for possible solutions to problems.

#### Prerequisites

**Software Dependencies**

- git
- GCC
- pkg-config
- cmake
- protoc (protobuf compiler) >= v29.1
- openssl
- openssl-dev
- rustup
- Java 11
- ziglang and zigbuild (for GNU Linux only)
- valkey (for testing)

**Valkey installation**

See the [Valkey installation guide](https://valkey.io/topics/installation/) to install the Valkey server and CLI.

> [!NOTE]
> **Windows users:** Valkey must be installed in WSL (Windows Subsystem for Linux) as the integration tests run Valkey server instances through WSL. See the **Dependencies installation for Windows** section below for detailed WSL and Valkey installation instructions.

**Dependencies installation for Ubuntu**

```bash
sudo apt update -y
sudo apt install -y openjdk-11-jdk git gcc pkg-config openssl libssl-dev unzip cmake
# Install rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
# Check that the Rust compiler is installed
rustc --version
```

Continue with **Install protobuf compiler** and **Install `ziglang` and `zigbuild`** below.

**Dependencies installation for CentOS**

```bash
sudo yum update -y
sudo yum install -y java-11-openjdk-devel git gcc pkgconfig openssl openssl-devel unzip cmake
# Install rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Continue with **Install protobuf compiler** and **Install `ziglang` and `zigbuild`** below.

**Dependencies installation for MacOS**

```bash
brew update
brew install openjdk@11 git gcc pkgconfig openssl cmake
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

Continue with **Install protobuf compiler** below.
It is not necessary to **Install `ziglang` and `zigbuild`** for MacOS.

**Dependencies installation for Windows**

> [!IMPORTANT]
> Windows users must install WSL (Windows Subsystem for Linux) to run integration tests, as the test suite uses WSL to run Valkey server instances.

**Step 1: Install WSL**

See the [How to install Linux on Windows with WSL](https://learn.microsoft.com/en-us/windows/wsl/install) for instructions how to install WSL.

**Step 2: Install Valkey in WSL**

Open your WSL terminal (Ubuntu in this example) and install Valkey:

```bash
# Update package list
sudo apt update

# Install dependencies
sudo apt install -y build-essential tcl

# Download and build Valkey
cd /tmp
wget https://github.com/valkey-io/valkey/archive/refs/tags/8.0.1.tar.gz
tar xzf 8.0.1.tar.gz
cd valkey-8.0.1
make
sudo make install

# Verify installation
valkey-server --version
valkey-cli --version
```

**Step 3: Install Windows Dependencies**

Option 1: Using winget (Windows Package Manager)

```powershell
# Install dependencies using winget
winget install --id Microsoft.OpenJDK.11
winget install --id Git.Git
winget install --id Kitware.CMake
winget install --id OpenSSL.OpenSSL

# Install Rust
# Download and run rustup-init.exe from https://rustup.rs/
# Or use winget:
winget install --id Rustlang.Rustup

# Verify Rust installation
rustc --version
```

Option 2: Using Chocolatey

```powershell
# Install Chocolatey if not already installed
# Run PowerShell as Administrator and execute:
Set-ExecutionPolicy Bypass -Scope Process -Force; [System.Net.ServicePointManager]::SecurityProtocol = [System.Net.ServicePointManager]::SecurityProtocol -bor 3072; iex ((New-Object System.Net.WebClient).DownloadString('https://community.chocolatey.org/install.ps1'))

# Install dependencies using Chocolatey
choco install openjdk11 -y
choco install git -y
choco install cmake -y
choco install openssl -y

# Install Rust
choco install rustup.install -y

# Verify Rust installation
rustc --version
```

Continue with **Install protobuf compiler** below.
It is not necessary to **Install `ziglang` and `zigbuild`** for Windows.

**Install protobuf compiler**

Only protobuf v29.1 is supported. Other versions are not supported and may cause build issues.

Various platform-specific zips can be found [here](https://github.com/protocolbuffers/protobuf/releases/tag/v29.1).
Choose the appropriate zip for your system and run the commands below, adjusting for the zip you chose:

For Linux-x86_64:

```bash
PB_REL="https://github.com/protocolbuffers/protobuf/releases"
curl -LO $PB_REL/download/v29.1/protoc-29.1-linux-x86_64.zip
unzip protoc-29.1-linux-x86_64.zip -d $HOME/.local
export PATH="$PATH:$HOME/.local/bin"
# Check that the protobuf compiler version 29.1 or higher is installed
protoc --version
```

For Windows (PowerShell):

```powershell
# Download protoc for Windows
$PB_REL = "https://github.com/protocolbuffers/protobuf/releases"
Invoke-WebRequest -Uri "$PB_REL/download/v29.1/protoc-29.1-win64.zip" -OutFile "protoc-29.1-win64.zip"

# Extract to a directory (e.g., C:\protoc)
Expand-Archive -Path "protoc-29.1-win64.zip" -DestinationPath "C:\protoc" -Force

# Add to PATH (for current session)
$env:PATH += ";C:\protoc\bin"

# To persist PATH, add it to system environment variables:
[Environment]::SetEnvironmentVariable("Path", $env:PATH + ";C:\protoc\bin", [EnvironmentVariableTarget]::User)

# Check that the protobuf compiler version 29.1 or higher is installed
protoc --version
```

> [!NOTE]
> For Linux/MacOS: You may wish to add the entire `export PATH` line to your shell configuration file to persist this path addition, either `.bashrc` or `.zshrc` depending on which shell you are using.
> For Windows: The PATH is automatically persisted when using the `SetEnvironmentVariable` command above.

**Install `ziglang` and `zigbuild`**

```bash
pip3 install ziglang
cargo install --locked cargo-zigbuild
```

#### Building and installation steps

Before starting this step, make sure you've installed all software dependencies.

1. Clone the repository:

    ```bash
    git clone https://github.com/valkey-io/valkey-glide.git
    cd valkey-glide/java
    ```

2. Build the Java wrapper (Choose a build option from the following and run it from the `java` folder):

    1. Enter the java directory:

    ```bash
    cd java
    ```

    1. Build the project:

    ```bash
    ./gradlew :client:buildAll
    ```

    To build the Rust library with mimalloc as its allocator (off by default), add `-PrustFeatures=mimalloc`.

### Linters

Development on the Java wrapper may involve changes in either the Java or Rust code. Each language has distinct linter tests that must be passed before committing changes.

Firstly, install the Rust linter

```bash
# Run from the `java` folder
# Will only need to run once during the installation process
rustup component add clippy rustfmt
cargo clippy --all-features --all-targets -- -D warnings
cargo fmt --manifest-path ./Cargo.toml --all
```

#### Language-specific Linters and Static Code Analysis

**Java:**
For Java, we use Spotless and SpotBugs.

1. Spotless

    ```bash
    # Run from the `java` folder
    ./gradlew :spotlessCheck # run first to see if there are any linting changes to make
    ./gradlew :spotlessApply # to apply these changes
    ```

2. SpotBugs

   To run SpotBugs and generate reports:

    ```bash
    # Run from the `java` folder
    ./gradlew spotbugsMain
    ```

   This command will generate HTML and XML reports in the `build/reports/spotbugs/` directory.

   To view the SpotBugs findings:
    - Open the HTML report located at `build/reports/spotbugs/main/spotbugs.html` in a web browser.
    - If you are using IntellJ Idea - open `build/reports/spotbugs/main/spotbugs.xml` in SpotBugs plugin as it will provide better experience.

   Ensure any new findings are addressed and fixed before committing and pushing your changes.

   _Note: The `spotbugs` task is currently configured to not fail the build on findings._

### Troubleshooting

Some troubleshooting issues:

- If the build fails after following the installation instructions, the `gradle` daemon may need to be
  restarted (`./gradlew --stop`) so that it recognizes changes to environment variables (e.g. `$PATH`). If that doesn't work,
  you may need to restart your machine. In particular, this may solve the following problems:
  - Failed to find `cargo` after `rustup`.
  - No Protobuf compiler (protoc) found.

## Running Examples App

An example app (`glide.examples.ExamplesApp`) is available under [examples project](../examples/java). To run the ExamplesApp against a local build of valkey-glide client, you can publish your JAR to local Maven repository as a dependency.

To publish to local maven run (default version `255.255.255`):

```bash
# Run from the `examples/java` folder
./gradlew publishToMavenLocal
```

You can then add the valkey-glide dependency to [examples project](../examples/java/build.gradle):

```gradle
repositories {
    mavenLocal()
}
dependencies {
    // Update to use version defined in the previous step
    implementation group: 'io.valkey', name: 'valkey-glide', version: '255.255.255'
}
```

Optionally: you can specify a snapshot release:

```bash
export GLIDE_RELEASE_VERSION=1.0.1-SNAPSHOT
./gradlew publishToMavenLocal
```

You can then add the valkey-glide dependency to [examples/java/build.gradle](../examples/java/build.gradle) with the version and classifier:

```gradle
repositories {
    mavenLocal()
}
dependencies {
    // Update to use version defined in the previous step
    implementation group: 'io.valkey', name: 'valkey-glide', version: '1.0.1-SNAPSHOT', classifier='osx-aarch_64'
}
```

### Test

There is no single aggregate `test` task; run the unit and integration suites separately (`:client:test` and `:integTest:test` below).

To run the unit tests, use the following command:

```bash
./gradlew :client:test
```

To run end-to-end tests, use the following command:

```bash
./gradlew :integTest:test
```

To run integration tests for pubsub feature:

```bash
./gradlew :integTest:pubsubTest
```

IT suite start the server for testing - standalone and cluster installation using `cluster_manager` script.
By default, it starts servers without TLS; to activate TLS add `-Dtls=true` to the command line:

```bash
./gradlew :integTest:test -Dtls=true
```

To run a single test, use the following command:

```bash
./gradlew :integTest:test --tests '*.set_and_get_without_options' --rerun
```

To run one class, use the following command:

```bash
./gradlew :client:test --tests 'BatchTests' --rerun
```

To run IT tests against an existing cluster and/or standalone endpoint, use:

```bash
./gradlew :integTest:test -Dcluster-endpoints=localhost:7000 -Dstandalone-endpoints=localhost:6379
```

If those endpoints use TLS, add `-Dtls=true` (applied to both endpoints):

```bash
./gradlew :integTest:test -Dcluster-endpoints=localhost:7000 -Dstandalone-endpoints=localhost:6379 -Dtls=true
```

You can combine this with test filter as well:

```bash
./gradlew :integTest:test -Dcluster-endpoints=localhost:7000 -Dstandalone-endpoints=localhost:6379 --tests 'BatchTests' -Dtls=true
```

To run server modules test (it doesn't start servers):

```bash
./gradlew :integTest:modulesTest -Dcluster-endpoints=localhost:7000 -Dtls=true
```

#### IAM Authentication Tests

To run [IAM authentication tests](integTest/src/test/java/glide/AuthTest.java) locally, set the following environment variables:

```bash
export AWS_ACCESS_KEY_ID=test_access_key
export AWS_SECRET_ACCESS_KEY=test_secret_key
export AWS_SESSION_TOKEN=test_session_token
```

If any of these environment variables are not set, IAM authentication tests will be skipped.

**Note:** IAM auth requires TLS, so these tests connect over TLS to the TLS test servers the `integTest` task always starts, trusting the harness CA (`utils/tls_crts/ca.crt`). No extra setup or `-Dtls=true` is needed.

**Note:** The credential values shown above (`test_access_key`, etc.) are arbitrary placeholder strings. The AWS SDK uses them to generate an authentication token, but the local test server doesn't validate the token. These tests verify that the IAM authentication flow works correctly (token generation, connection establishment, and token refresh), not that the credentials are valid.

**Important:** `System.setProperty()` does NOT work for setting AWS credentials because the Rust AWS SDK reads from the OS process environment, not JVM properties. Credentials must be set as OS environment variables **before** the JVM starts.

#### DNS Tests

To run [DNS tests](integTest/src/test/java/glide/DnsTest.java) locally:

1. Add the following entries to your hosts file:
   - Linux/macOS: `/etc/hosts`
   - Windows: `C:\Windows\System32\drivers\etc\hosts`

   ```text
   127.0.0.1 valkey.glide.test.tls.com
   127.0.0.1 valkey.glide.test.no_tls.com
   ::1 valkey.glide.test.tls.com
   ::1 valkey.glide.test.no_tls.com
   ```

2. Set the environment variable:

   ```bash
   export VALKEY_GLIDE_DNS_TESTS_ENABLED=1
   ```

If the environment variable is not set, DNS tests will be skipped.

### JaCoCo Code Coverage Results

JaCoCo results are automatically generated just by running the tests (due to the `finalizedBy jacocoTestReport` task). The generated files are located in `client/build/reports/jacoco` and `integTest/build/reports/jacoco`

### Generate files

To (re)generate protobuf code, use the following command:

```bash
./gradlew protobuf
```

### Contributing new ValKey commands

A Valkey command can either have a standalone or cluster implementation which is dependent on their specifications.

- A node is an instance of a Valkey server, and a valkey cluster is composed of multiple nodes working in tandem.
- A cluster command will require a note to indicate a node will follow a specific routing.
Refer to <https://valkey.io/docs/topics/cluster-spec> for more details on how hash slots work for cluster commands.

When you start implementing a new command, check the [command_request.proto](https://github.com/valkey-io/valkey-glide/blob/main/glide-core/src/protobuf/command_request.proto) and [request_type.rs](https://github.com/valkey-io/valkey-glide/blob/main/glide-core/src/request_type.rs) files to see whether the command has already been implemented in another language such as Python or Node.js.

Standalone and cluster clients both extend [BaseClient.java](https://github.com/valkey-io/valkey-glide/blob/main/java/client/src/main/java/glide/api/BaseClient.java) and implement methods from the interfaces listed in `java/client/src/main/java/glide/api/commands`.
The return types of these methods are in the form of a `CompletableFuture`, which fulfill the purpose of the asynchronous features of the program.

### Tests

When implementing a command, include both a unit test and an integration test.

Implement unit tests in the following files:

- [GlideClientTest.java](https://github.com/valkey-io/valkey-glide/blob/main/java/client/src/test/java/glide/api/GlideClientTest.java) for standalone commands.
- [GlideClusterClientTest.java](https://github.com/valkey-io/valkey-glide/blob/main/java/client/src/test/java/glide/api/GlideClusterClientTest.java) for cluster commands.
These files are found in the java/client/src/test/java/glide/api path.

Implement integration tests in the following files:

- [BatchTests.java](https://github.com/valkey-io/valkey-glide/blob/main/java/client/src/test/java/glide/api/models/BatchTests.java) (standalone and cluster).
- [BatchTestsUtilities.java](https://github.com/valkey-io/valkey-glide/blob/main/java/integTest/src/test/java/glide/BatchTestUtilities.java) (standalone and cluster).
- [SharedCommandTests.java](https://github.com/valkey-io/valkey-glide/blob/main/java/integTest/src/test/java/glide/SharedCommandTests.java) (standalone and cluster).
- [cluster/CommandTests.java](https://github.com/valkey-io/valkey-glide/blob/main/java/integTest/src/test/java/glide/cluster/CommandTests.java) (cluster).
- [standalone/CommandTests.java](https://github.com/valkey-io/valkey-glide/blob/main/java/integTest/src/test/java/glide/standalone/CommandTests.java) (standalone).
For commands that have options, create a separate file for the optional values.

[BaseBatch.java](https://github.com/valkey-io/valkey-glide/blob/main/java/client/src/main/java/glide/api/models/BaseBatch.java) will add the command to the Batches API.
Refer to [this](https://github.com/valkey-io/valkey-glide/tree/main/java/client/src/main/java/glide/api/commands) link to view the interface directory.
Refer to <https://valkey.io/docs/topics/transactions/> and <https://valkey.io/topics/pipelining> for more details about how Batches work in Valkey.

### Javadocs

[BaseBatch.java](https://github.com/valkey-io/valkey-glide/blob/main/java/client/src/main/java/glide/api/models/BaseBatch.java) and the methods within the command interfaces will both contain documentation on how the command operates.
In the command interface each command's javadoc should contain:

- Detail on when Valkey started supporting the command (if it wasn't initially implemented in 6.0.0 or before).
- A link to the Valkey documentation.
- Information about the function parameters.
- Any glide-core implementation details, such as how glide-core manages default routing for the command. Reference this [link](https://github.com/valkey-io/valkey-glide/blob/4df0dd939b515dbf9da0a00bfca6d3ad2f27440b/java/client/src/main/java/glide/api/commands/SetBaseCommands.java#L119) for an example.
- The command's return type. In the [BaseBatch.java](https://github.com/valkey-io/valkey-glide/blob/main/java/client/src/main/java/glide/api/models/BaseBatch.java) file, include "Command Response" before specifying the return type.

### Previous PR's

Refer to [closed-PRs](https://github.com/valkey-io/valkey-glide/pulls?q=is%3Apr+is%3Aclosed+label%3Ajava) to see commands that have been previously merged.

### JNI naming and signatures

The Java client now uses JNI (Java Native Interface) for direct communication with the Rust core library. Native methods are declared in `GlideNativeBridge.java` and implemented in the Rust `lib.rs` file. The JNI layer handles marshalling data between Java and Rust, including command serialization, response parsing, and callback management.

### Recommended extensions for VS Code

- [rust-analyzer](https://marketplace.visualstudio.com/items?itemName=rust-lang.rust-analyzer) - Rust language support for VSCode.
- [spotless-gradle](https://marketplace.visualstudio.com/items?itemName=richardwillis.vscode-spotless-gradle) - Spotless Gradle plugin for VSCode.
- [gradle](https://marketplace.visualstudio.com/items?itemName=vscjava.vscode-gradle) - Gradle extension for Java.

### Recommended extensions for IntelliJ

- [spotless-gradle](https://plugins.jetbrains.com/plugin/18321-spotless-gradle) - Spotless Gradle plugin for IntelliJ.
- [lombok](https://plugins.jetbrains.com/plugin/6317-lombok) - Lombok plugin for IntelliJ.
- [SpotBugs](https://plugins.jetbrains.com/plugin/14014-spotbugs) - SpotBugs plugin for IntelliJ.

## Community and Feedback

We encourage you to join our community to support, share feedback, and ask questions. You can approach us for anything on our Valkey Slack: [Join Valkey Slack](https://join.slack.com/t/valkey-oss-developer/shared_invite/zt-2nxs51chx-EB9hu9Qdch3GMfRcztTSkQ).
