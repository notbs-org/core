FROM registry.access.redhat.com/ubi9/ubi@sha256:6636b79fba9e5044360366f189333c30b5ce528efd92c40c68b074592b971fcd
SHELL ["/bin/bash", "-e", "-u", "-o", "pipefail", "-c"]
RUN dnf upgrade -y --refresh \
    && dnf install -y git-core tar gzip unzip findutils libicu \
    && dnf clean all

RUN case "$(uname -m)" in \
        x86_64) arch=x64; jdk_sha=bb8a93f9ae6e7a693b2b721e85dbeff26ae1a77447985a8d7afcdd9c7cf6222e ;; \
        aarch64) arch=aarch64; jdk_sha=8c72816a6b308842d5ed1f13e5826b69c567da4784f7238d7e800efa71fe54b1 ;; \
        ppc64le) arch=ppc64le; jdk_sha=4d3d75690785cf593002446005427bb3c61de163f2469343572cdcb0d258ed62 ;; \
        s390x) arch=s390x; jdk_sha=cb4cc8f52538c9a0e2bccdab5ea5e7cb1b14c1731e752f1f764ccc376fcb2225 ;; \
        *) echo 'No verified build JDK for this architecture' >&2; exit 2 ;; \
    esac \
    && curl -fsSL --retry 5 --retry-max-time 120 --connect-timeout 20 --max-time 180 \
        -o /tmp/jdk.tgz "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_${arch}_linux_hotspot_21.0.13.1_2.tar.gz" \
    && printf '%s  %s\n' "$jdk_sha" /tmp/jdk.tgz | sha256sum --check \
    && mkdir /opt/build-jdk \
    && tar -xzf /tmp/jdk.tgz --strip-components=1 -C /opt/build-jdk \
    && rm /tmp/jdk.tgz
RUN (curl -fsSL --retry 2 --retry-max-time 120 --connect-timeout 15 --max-time 90 \
        -o /tmp/maven.zip https://repo.maven.apache.org/maven2/org/apache/maven/apache-maven/3.9.16/apache-maven-3.9.16-bin.zip \
     || curl -fsSL --retry 2 --retry-max-time 180 --connect-timeout 20 --max-time 120 \
        -o /tmp/maven.zip https://maven-central.storage-download.googleapis.com/maven2/org/apache/maven/apache-maven/3.9.16/apache-maven-3.9.16-bin.zip \
     || curl -fsSL --retry 2 --retry-max-time 900 --connect-timeout 20 --max-time 300 \
        -o /tmp/maven.zip https://archive.apache.org/dist/maven/maven-3/3.9.16/binaries/apache-maven-3.9.16-bin.zip) \
    && printf '%s  %s\n' ed41650d42485cfc243fad22158caf9cbb5dc408ce7a09ddb94dd42a019de929ca43065bfa450612cf12bf78b5cafa3884b96c090de326ff590448c933454af3 /tmp/maven.zip | sha512sum --check \
    && unzip -q /tmp/maven.zip -d /opt \
    && rm /tmp/maven.zip
# Maven 3.9.16 includes Guava 33.6.0-jre (CVE-2026-102554).
# Keep the upstream Maven archive checksum and patch only the verified library,
# using the same reviewed Guava version and hash as preview identity.
RUN (curl -fsSL --retry 2 --retry-max-time 120 --connect-timeout 15 --max-time 90 \
        -o /tmp/guava.jar https://repo.maven.apache.org/maven2/com/google/guava/guava/33.8.0-jre/guava-33.8.0-jre.jar \
     || curl -fsSL --retry 2 --retry-max-time 180 --connect-timeout 20 --max-time 120 \
        -o /tmp/guava.jar https://maven-central.storage-download.googleapis.com/maven2/com/google/guava/guava/33.8.0-jre/guava-33.8.0-jre.jar \
     || curl -fsSL --retry 2 --retry-max-time 300 --connect-timeout 20 --max-time 120 \
        -o /tmp/guava.jar https://repo1.maven.org/maven2/com/google/guava/guava/33.8.0-jre/guava-33.8.0-jre.jar) \
    && printf '%s  %s\n' 97b79ec3f2c0a6313a0c2df51ce1abdf8907e6531803467b81efcaaf99b35161 /tmp/guava.jar | sha256sum --check \
    && test -f /opt/apache-maven-3.9.16/lib/guava-33.6.0-jre.jar \
    && rm /opt/apache-maven-3.9.16/lib/guava-33.6.0-jre.jar \
    && install -m 0644 /tmp/guava.jar /opt/apache-maven-3.9.16/lib/guava-33.8.0-jre.jar \
    && rm /tmp/guava.jar \
    && test "$(find /opt/apache-maven-3.9.16/lib -maxdepth 1 -name 'guava-*.jar' | wc -l)" -eq 1
ENV JAVA_HOME=/opt/build-jdk \
    PATH=/opt/build-jdk/bin:$PATH \
    CI=true \
    WIREIT_PARALLEL=1 \
    MAVEN_OPTS="-Xmx1150m -XX:ActiveProcessorCount=2 -Djava.awt.headless=true" \
    NODE_OPTIONS=--max-old-space-size=1096
ENV PATH=/opt/apache-maven-3.9.16/bin:$PATH
RUN java -version && mvn --version
LABEL org.opencontainers.image.source="https://github.com/notbs-org/core" \
      org.opencontainers.image.title="Not Another Business System Java Maven CI builder" \
      org.opencontainers.image.version="jdk21.0.13.1_2-maven3.9.16-guava33.8.0"
