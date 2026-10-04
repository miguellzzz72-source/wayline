{{- define "wayline.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "wayline.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else if contains (include "wayline.name" .) .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name (include "wayline.name" .) | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}

{{- define "wayline.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
{{ include "wayline.selectorLabels" . }}
app.kubernetes.io/version: {{ .Values.image.tag | default .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "wayline.selectorLabels" -}}
app.kubernetes.io/name: {{ include "wayline.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/component: all
{{- end }}

{{/* The DNS port inside the pod: 53 on the host network, else dnsPort. */}}
{{- define "wayline.dnsPort" -}}
{{- if .Values.hostNetwork }}53{{ else }}{{ .Values.dnsPort }}{{ end }}
{{- end }}

{{/* REQ: DNS-002/003 — encrypted DNS is on, and the TLS Secret that serves it. */}}
{{- define "wayline.encrypted" -}}
{{- if or .Values.encrypted.dot.enabled .Values.encrypted.doh.enabled }}true{{ end }}
{{- end }}
{{- define "wayline.tlsSecret" -}}
{{- if .Values.encrypted.tls.certManager.enabled }}{{ include "wayline.fullname" . }}-dns-tls{{ else }}{{ .Values.encrypted.tls.secretName }}{{ end }}
{{- end }}
{{/* Ports inside the pod: the Service port on the host network, else an unprivileged one. */}}
{{- define "wayline.dotPort" -}}
{{- if .Values.hostNetwork }}{{ .Values.encrypted.dot.port }}{{ else }}8853{{ end }}
{{- end }}
{{- define "wayline.dohPort" -}}
{{- if .Values.hostNetwork }}{{ .Values.encrypted.doh.port }}{{ else }}8443{{ end }}
{{- end }}
