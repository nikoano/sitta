FROM gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5
ARG TARGETARCH
ARG RELEASE=""
COPY --chmod=755 sitta${RELEASE:+-linux-${TARGETARCH}} /usr/local/bin/sitta
USER 65532:65532
WORKDIR /var/lib/sitta
ENV SITTA_LISTEN=0.0.0.0:5000
EXPOSE 5000
ENTRYPOINT ["/usr/local/bin/sitta"]
CMD ["serve"]
