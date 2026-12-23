FROM docker.io/library/busybox:1.37.0@sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028
COPY index.html /www/
CMD ["httpd", "-f", "-p", "8080", "-h", "/www"]
