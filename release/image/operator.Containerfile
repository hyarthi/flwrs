# The flwrs operator's image: the static program on Alpine (for its CA
# certificates). Built by release/image.sh, as the server's.
ARG BASE=docker.io/library/alpine:3.25
FROM $BASE

ARG VERSION
# image.sh names it for every image.
ARG FLAVOUR
LABEL org.opencontainers.image.title="flwrs-operator" \
      org.opencontainers.image.version="$VERSION" \
      org.opencontainers.image.source="https://github.com/hyarthi/flwrs" \
      org.opencontainers.image.documentation="https://github.com/hyarthi/flwrs/blob/main/operator/README.md" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.description="The flwrs Kubernetes operator: flwrs clusters and scenes as resources"

# flwrs-operator, crds.yaml, licenses/.
COPY bundle/ /opt/flwrs-operator/

USER 10001:10001
ENTRYPOINT ["/opt/flwrs-operator/flwrs-operator"]
CMD ["run"]
