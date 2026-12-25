# What `iv-microvm` needs to exist already: a MicroVM image, made from a container
# image in ECR. iv only runs it. See ../README.md for the order to apply it in.

terraform {
  required_version = ">= 1.9"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.61"
    }
    # The aws provider's `aws_lambdamicrovms_image` can't yet set hooks or
    # memory.
    awscc = {
      source  = "hashicorp/awscc"
      version = "~> 1.90"
    }
    archive = {
      source  = "hashicorp/archive"
      version = "~> 2.7"
    }
  }
}

variable "region" {
  type        = string
  description = "A region with Lambda MicroVMs."
}

variable "name" {
  type        = string
  description = "Names everything here."
  default     = "iv-workspace"
}

variable "image_tag" {
  type        = string
  description = "The tag pushed to the ECR repository. Its digest is what's used."
  default     = "latest"
}

variable "base_image_version" {
  type        = string
  description = "The version of AWS's al2023-1 MicroVM base image: `aws lambda-microvms list-managed-microvm-image-versions` lists them."
}

variable "memory_mib" {
  type        = number
  description = "Baseline memory: 512, 1024, 2048, 4096 or 8192. A vCPU comes with each 2 GiB, and a VM may burst to four times both."
  default     = 8192
}

provider "aws" {
  region = var.region
}

provider "awscc" {
  region = var.region
}

data "aws_caller_identity" "current" {}
data "aws_partition" "current" {}

# MARK: The container image

resource "aws_ecr_repository" "workspace" {
  name                 = var.name
  image_tag_mutability = "MUTABLE"
  force_delete         = true
}

resource "aws_ecr_lifecycle_policy" "workspace" {
  repository = aws_ecr_repository.workspace.name
  policy = jsonencode({
    rules = [{
      rulePriority = 1
      description  = "These are several gigabytes each."
      selection    = { tagStatus = "any", countType = "imageCountMoreThan", countNumber = 3 }
      action       = { type = "expire" }
    }]
  })
}

data "aws_ecr_image" "workspace" {
  repository_name = aws_ecr_repository.workspace.name
  image_tag       = var.image_tag
}

# MARK: The build's source, a Dockerfile naming it

data "archive_file" "source" {
  type        = "zip"
  output_path = "${path.module}/.terraform/source.zip"
  source {
    filename = "Dockerfile"
    content  = "FROM ${aws_ecr_repository.workspace.repository_url}@${data.aws_ecr_image.workspace.image_digest}\n"
  }
}

resource "aws_s3_bucket" "source" {
  bucket_prefix = "${var.name}-"
  force_destroy = true
}

resource "aws_s3_bucket_public_access_block" "source" {
  bucket                  = aws_s3_bucket.source.id
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_object" "source" {
  bucket = aws_s3_bucket.source.id
  # Named for its content, so a new digest is a new image version.
  key    = "${data.archive_file.source.output_sha256}.zip"
  source = data.archive_file.source.output_path
}

# MARK: The role that builds it

resource "aws_iam_role" "build" {
  name_prefix = "${var.name}-build-"
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Action    = "sts:AssumeRole"
      Principal = { Service = "lambda.amazonaws.com" }
      Condition = {
        StringEquals = { "aws:SourceAccount" = data.aws_caller_identity.current.account_id }
      }
    }]
  })
}

resource "aws_iam_role_policy" "build" {
  role = aws_iam_role.build.id
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Effect   = "Allow"
        Action   = "s3:GetObject"
        Resource = "${aws_s3_bucket.source.arn}/*"
      },
      {
        Effect   = "Allow"
        Action   = "ecr:GetAuthorizationToken"
        Resource = "*"
      },
      {
        Effect = "Allow"
        Action = [
          "ecr:BatchCheckLayerAvailability",
          "ecr:BatchGetImage",
          "ecr:GetDownloadUrlForLayer",
        ]
        Resource = aws_ecr_repository.workspace.arn
      },
      {
        Effect   = "Allow"
        Action   = ["logs:CreateLogGroup", "logs:CreateLogStream", "logs:PutLogEvents"]
        Resource = "arn:${data.aws_partition.current.partition}:logs:${var.region}:${data.aws_caller_identity.current.account_id}:log-group:/aws/lambda-microvms/${var.name}*"
      },
    ]
  })
}

# MARK: The MicroVM image

resource "awscc_lambda_microvm_image" "workspace" {
  name               = var.name
  description        = "A checkout of iv with a warm build, serving its tools."
  build_role_arn     = aws_iam_role.build.arn
  base_image_arn     = "arn:${data.aws_partition.current.partition}:lambda:${var.region}:aws:microvm-image:al2023-1"
  base_image_version = var.base_image_version
  code_artifact      = { uri = "s3://${aws_s3_bucket.source.id}/${aws_s3_object.source.key}" }

  # What `docker build` makes on an Apple silicon Mac.
  cpu_configurations = [{ architecture = "ARM_64" }]
  resources          = [{ minimum_memory_in_mi_b = var.memory_mib }]

  # `ivcli serve` answers `ready` once it's listening, so the snapshot has it
  # running.
  hooks = {
    port                = 8080
    microvm_image_hooks = { ready = "ENABLED", ready_timeout_in_seconds = 300 }
  }

  additional_os_capabilities = []
  egress_network_connectors  = ["arn:${data.aws_partition.current.partition}:lambda:${var.region}:aws:network-connector:aws-network-connector:INTERNET_EGRESS"]
  environment_variables      = []
  logging                    = { cloudwatch = { log_group = "/aws/lambda-microvms/${var.name}" } }

  depends_on = [aws_iam_role_policy.build]
}

# MARK: What `iv-microvm` may do

# Attach it to whoever runs iv.
resource "aws_iam_policy" "run" {
  name_prefix = "${var.name}-run-"
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect = "Allow"
      Action = [
        "lambda:CreateMicrovmAuthToken",
        "lambda:GetMicrovm",
        "lambda:GetMicrovmImage",
        "lambda:GetMicrovmImageVersion",
        "lambda:RunMicrovm",
        "lambda:TerminateMicrovm",
      ]
      # MicroVMs have no ARNs of their own: they go by their image's.
      Resource = "arn:${data.aws_partition.current.partition}:lambda:${var.region}:${data.aws_caller_identity.current.account_id}:microvm-image:${var.name}*"
    }]
  })
}

output "repository" {
  description = "Where to push the container image."
  value       = aws_ecr_repository.workspace.repository_url
}

output "image" {
  description = "IV_MICROVM_IMAGE."
  value       = awscc_lambda_microvm_image.workspace.image_arn
}

output "image_version" {
  description = "IV_MICROVM_IMAGE_VERSION."
  value       = awscc_lambda_microvm_image.workspace.latest_active_image_version
}

output "run_policy" {
  description = "The policy `iv-microvm` needs."
  value       = aws_iam_policy.run.arn
}
