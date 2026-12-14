FROM maven:3.9.16-eclipse-temurin-25 AS build
WORKDIR /workspace
COPY pom.xml .
COPY src ./src
RUN mvn -B -DskipTests package

FROM eclipse-temurin:25.0.5.1_2-jre
WORKDIR /deployments
COPY --from=build /workspace/target/quarkus-app/ ./
EXPOSE 8080
ENV JAVA_OPTS="-Dquarkus.http.host=0.0.0.0"
ENTRYPOINT ["java","-jar","quarkus-run.jar"]
