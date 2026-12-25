ARG BUILD_FROM
# The add-on copies its binary out of the standalone govee2mqtt image. CI pins
# this to the release being built. The default, for test-addon and for
# Supervisor local builds, which do not set GOVEE_IMAGE, moves only with a
# release. To package the newest main build instead, set it to
# ghcr.io/florianhorner/govee2mqtt:main.
ARG GOVEE_IMAGE=ghcr.io/florianhorner/govee2mqtt:latest
FROM ${GOVEE_IMAGE} AS govee2mqtt
FROM $BUILD_FROM
COPY run.sh /run.sh
COPY --from=govee2mqtt /app/govee /app/
COPY --from=govee2mqtt /app/assets /app/assets/
COPY --from=govee2mqtt /app/AmazonRootCA1.pem /app/
CMD [ "/run.sh" ]
